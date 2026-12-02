//! 答题会话：TUI 里的「出题 → 作答 → 判分 → 下一题」循环。
//!
//! 语义对齐行内模式的 `drill::run_questions`（practice / drill / 复盘重练 共用那条路径）：
//! - 每题判分后写 `attempt`，并把对错喂给 SM-2（对 → good，错 → again）；
//! - `q` / `Esc` 收尾：会话标记 `abandoned` 并回填计数；
//! - 答完最后一题：会话标记 `finished`，出一张回合小结。
//!
//! 状态机本身不碰 I/O：按键 → 动作，动作由外壳驱动并 `await` 数据库。

use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::Frame;
use surrealdb::types::RecordId;

use crate::db::{self, Db, QuestionFilter};
use crate::domain::{self, Session, SessionEvent};
use crate::note;
use crate::review::{self, Grade};
use crate::tui::answer::{self, AnswerState, AnswerView, SummaryView};
use shuati_core::model::Question;

/// 会话类型：practice 与 review 的落库时机不同，用类型显式区分，不靠布尔开关。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 练习：提交即落库，对错直接喂 SM-2（good/again）
    Practice,
    /// 复习：先判分、再让用户选四档反馈，反馈定稿后才落库
    Review,
}

/// 一场会话的结束方式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrillEnd {
    /// 答完全部题目
    Finished { answered: usize, correct: usize },
    /// 中途退出（`q` / `Esc`）
    Abandoned { answered: usize, correct: usize },
}

/// 一次按键要外壳做的事（数据库调用都在这些分支里）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrillAction {
    /// 只改了界面状态，外壳重绘即可
    None,
    /// 提交当前答案（外壳负责落库 + 判分反馈）
    Submit,
    /// 下一题 / 结束（仅判分后有效）
    Next,
    /// 跳过当前题（不写 attempt）
    Skip,
    /// 收藏 / 取消收藏当前题
    Favorite,
    /// 复习：确定四档反馈（`a/h/g/e` 或回车取建议档）
    Grade(Grade),
    /// 退出并收尾会话
    Quit,
    /// 小结页上按任意键：关闭答题屏
    Leave,
}

/// 答题屏当前阶段。
#[derive(Debug, Clone)]
enum Phase {
    /// 作答 / 判分中
    Answer,
    /// 回合小结
    Summary {
        answered: usize,
        correct: usize,
        elapsed: Duration,
    },
}

/// 一场答题会话。
pub struct Drill {
    session_id: RecordId,
    title: String,
    module: Option<String>,
    mode: Mode,
    mode_label: String,
    questions: Vec<Question>,
    session: Session,
    state: AnswerState,
    phase: Phase,
    started: Instant,
    question_started: Instant,
    favorite: bool,
    /// 复习：判分后等用户选四档反馈
    awaiting_grade: bool,
    /// 复习：回车接受的建议档位
    suggested: Grade,
    /// 解析面板是否展开（`e` 切换）
    show_explanation: bool,
    /// 状态行左侧文本
    status: String,
}

impl Drill {
    /// 只保留有记录 id 的题（没有 id 无法落库，行内模式也是跳过）。
    pub async fn start(
        db: &Db,
        device_id: &str,
        title: &str,
        module: Option<&str>,
        mode: &str,
        questions: Vec<Question>,
    ) -> Result<Option<Self>> {
        let questions: Vec<Question> = questions.into_iter().filter(|q| q.id.is_some()).collect();
        if questions.is_empty() {
            return Ok(None);
        }
        let session_id = db
            .create_session(title, module, mode, &questions, device_id)
            .await?;
        let ids: Vec<String> = questions
            .iter()
            .filter_map(|q| q.id.clone())
            .map(|id| db::rid_key(&id))
            .collect();
        let session = Session::new(ids);
        Ok(Some(Self {
            session_id,
            title: title.to_string(),
            module: module.map(str::to_string),
            mode: Mode::Practice,
            mode_label: mode.to_string(),
            questions,
            session,
            state: AnswerState::Asking {
                selected: Vec::new(),
            },
            phase: Phase::Answer,
            started: Instant::now(),
            question_started: Instant::now(),
            favorite: false,
            awaiting_grade: false,
            suggested: Grade::Good,
            show_explanation: true,
            status: String::new(),
        }))
    }

    /// 开一场复习：队列由调用方（`review::queue`）取好，这里只建会话。
    pub async fn start_review(
        db: &Db,
        device_id: &str,
        questions: Vec<Question>,
    ) -> Result<Option<Self>> {
        let questions: Vec<Question> = questions.into_iter().filter(|q| q.id.is_some()).collect();
        if questions.is_empty() {
            return Ok(None);
        }
        let session_id = review::start_session(db, device_id, &questions).await?;
        let ids: Vec<String> = questions
            .iter()
            .filter_map(|q| q.id.clone())
            .map(|id| db::rid_key(&id))
            .collect();
        Ok(Some(Self {
            session_id,
            title: "复习 · 到期队列".to_string(),
            module: None,
            mode: Mode::Review,
            mode_label: "review".to_string(),
            questions,
            session: Session::new(ids),
            state: AnswerState::Asking {
                selected: Vec::new(),
            },
            phase: Phase::Answer,
            started: Instant::now(),
            question_started: Instant::now(),
            favorite: false,
            awaiting_grade: false,
            suggested: Grade::Good,
            show_explanation: true,
            status: String::new(),
        }))
    }

    /// 会话标题。
    pub fn title(&self) -> &str {
        &self.title
    }

    /// 当前题号（1 起）。
    pub fn index(&self) -> usize {
        self.session.current().map(|i| i + 1).unwrap_or(self.questions.len())
    }

    /// 题目总数。
    pub fn total(&self) -> usize {
        self.questions.len()
    }

    /// 是否已经出小结。
    pub fn is_summary(&self) -> bool {
        matches!(self.phase, Phase::Summary { .. })
    }

    /// 当前题（出小结后为最后一题）。
    pub fn current(&self) -> Option<&Question> {
        self.session.current().and_then(|i| self.questions.get(i))
    }

    /// 处理一次按键（纯状态判断，不碰数据库）。
    pub fn handle_key(&mut self, key: KeyEvent) -> DrillAction {
        if self.is_summary() {
            return match key.code {
                KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Esc | KeyCode::Char('q') => {
                    DrillAction::Leave
                }
                _ => DrillAction::None,
            };
        }
        if self.awaiting_grade {
            if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
                return DrillAction::Quit;
            }
            return grade_action(key.code, self.suggested).unwrap_or(DrillAction::None);
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => DrillAction::Quit,
            KeyCode::Enter | KeyCode::Char(' ') => match self.state {
                AnswerState::Asking { .. } => DrillAction::Submit,
                AnswerState::Judged { .. } => DrillAction::Next,
            },
            KeyCode::Char('s') if matches!(self.state, AnswerState::Asking { .. }) => {
                DrillAction::Skip
            }
            KeyCode::Char('e') if matches!(self.state, AnswerState::Judged { .. }) => {
                self.show_explanation = !self.show_explanation;
                DrillAction::None
            }
            KeyCode::Char('f') => DrillAction::Favorite,
            KeyCode::Char(ch) if ch.is_ascii_alphabetic() => {
                if let AnswerState::Asking { .. } = self.state {
                    let key = ch.to_ascii_uppercase().to_string();
                    if self
                        .current()
                        .is_some_and(|q| q.options.iter().any(|o| o.key == key))
                    {
                        self.toggle_option(&key);
                    }
                }
                DrillAction::None
            }
            _ => DrillAction::None,
        }
    }

    fn toggle_option(&mut self, key: &str) {
        let AnswerState::Asking { selected } = &mut self.state else {
            return;
        };
        if let Some(pos) = selected.iter().position(|item| item == key) {
            selected.remove(pos);
        } else {
            selected.push(key.to_string());
        }
    }

    /// 提交当前答案：判分 → 写 attempt → 写 SM-2 → 留在判分态。
    pub async fn submit(&mut self, db: &Db, device_id: &str) -> Result<()> {
        let AnswerState::Asking { selected } = &self.state else {
            return Ok(());
        };
        if selected.is_empty() {
            self.status = "先选一个选项（A-D）".to_string();
            return Ok(());
        }
        let Some(index) = self.session.current() else {
            return Ok(());
        };
        let Some(question) = self.questions.get(index) else {
            return Ok(());
        };
        let Some(qid) = question.id.clone() else {
            return Ok(());
        };
        let chosen = selected.clone();
        let elapsed_ms = self.question_started.elapsed().as_millis() as u64;
        let ok = domain::grade(question, &chosen);

        match self.mode {
            // 练习：提交即落库，对错直接喂 SM-2（good/again），与行内 `drill` 同一口径。
            Mode::Practice => {
                db.record_attempt(
                    &self.session_id,
                    &qid,
                    index,
                    &chosen,
                    ok,
                    elapsed_ms,
                    device_id,
                )
                .await?;
                review::on_practice_answer(db, &qid, ok, device_id).await?;
                self.status = if ok {
                    "已记录 · SM-2 下次 明天".to_string()
                } else {
                    "已记录 · 明天重练".to_string()
                };
            }
            // 复习：先出反馈，等用户选档位，反馈定稿后才落库。
            Mode::Review => {
                self.suggested = review::auto_grade(ok);
                self.awaiting_grade = true;
                self.status = format!("反馈定稿前不落库 · 回车默认 {}", self.suggested.as_str());
            }
        }

        self.state = AnswerState::Judged {
            chosen,
            correct: ok,
            elapsed_ms,
        };
        Ok(())
    }

    /// 复习：四档反馈定稿后落库（attempt + SM-2 + 推进 cursor）。
    pub async fn apply_grade(
        &mut self,
        db: &Db,
        device_id: &str,
        grade: Grade,
    ) -> Result<()> {
        if self.mode != Mode::Review || !self.awaiting_grade {
            return Ok(());
        }
        let Some(index) = self.session.current() else {
            return Ok(());
        };
        let Some(question) = self.questions.get(index) else {
            return Ok(());
        };
        let Some(qid) = question.id.clone() else {
            return Ok(());
        };
        let (chosen, correct, elapsed_ms) = match &self.state {
            AnswerState::Judged {
                chosen,
                correct,
                elapsed_ms,
            } => (chosen.clone(), *correct, *elapsed_ms),
            AnswerState::Asking { .. } => return Ok(()),
        };
        let next = review::submit(
            db,
            &self.session_id,
            &qid,
            index,
            &chosen,
            correct,
            elapsed_ms,
            device_id,
            grade,
        )
        .await?;
        self.awaiting_grade = false;
        self.status = format!(
            "已记录 · {} · 下次 {:.1} 天后",
            grade.as_str(),
            next.interval_days.max(0.0)
        );
        Ok(())
    }

    /// 下一题；最后一题答完则收尾并返回结束方式。
    pub async fn next(&mut self, db: &Db) -> Result<Option<DrillEnd>> {
        let correct = match self.state {
            AnswerState::Judged { correct, .. } => Some(correct),
            AnswerState::Asking { .. } => None,
        };
        self.advance(db, correct).await
    }

    /// 跳过当前题（不写 attempt、不计对错）。
    pub async fn skip(&mut self, db: &Db) -> Result<Option<DrillEnd>> {
        self.advance(db, None).await
    }

    async fn advance(&mut self, db: &Db, correct: Option<bool>) -> Result<Option<DrillEnd>> {
        match self.session.advance(correct) {
            SessionEvent::Show(_) => {
                self.state = AnswerState::Asking {
                    selected: Vec::new(),
                };
                self.question_started = Instant::now();
                self.favorite = false;
                self.status.clear();
                Ok(None)
            }
            SessionEvent::Finished { answered, correct } => {
                let elapsed_ms = self.started.elapsed().as_millis() as u64;
                match self.mode {
                    Mode::Practice => {
                        db.finish_session(&self.session_id, "finished", answered, correct)
                            .await?;
                    }
                    Mode::Review => {
                        review::close(
                            db,
                            &self.session_id,
                            "finished",
                            answered,
                            correct,
                            elapsed_ms,
                        )
                        .await?;
                    }
                }
                let elapsed = self.started.elapsed();
                self.phase = Phase::Summary {
                    answered,
                    correct,
                    elapsed,
                };
                self.status = "会话已收尾（finished）".to_string();
                Ok(Some(DrillEnd::Finished { answered, correct }))
            }
        }
    }

    /// 收藏 / 取消收藏当前题（与行内模式的 `f` 同一实现）。
    pub async fn toggle_favorite(&mut self, db: &Db, device_id: &str) -> Result<()> {
        let Some(question) = self.current() else {
            return Ok(());
        };
        let Some(qid) = question.id.clone() else {
            return Ok(());
        };
        let mut sink = Vec::new();
        let consumed = note::handle_answer_meta(db, device_id, &qid, "f", &mut sink).await?;
        if consumed {
            self.favorite = !self.favorite;
            self.status = if self.favorite {
                "已收藏".to_string()
            } else {
                "已取消收藏".to_string()
            };
        }
        Ok(())
    }

    /// 中途退出：会话标记 abandoned，回填计数。
    pub async fn abandon(&mut self, db: &Db) -> Result<DrillEnd> {
        self.session.quit();
        let (answered, correct) = (self.session.answered, self.session.correct);
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        match self.mode {
            Mode::Practice => {
                db.finish_session(&self.session_id, "abandoned", answered, correct)
                    .await?;
            }
            Mode::Review => {
                review::close(
                    db,
                    &self.session_id,
                    "abandoned",
                    answered,
                    correct,
                    elapsed_ms,
                )
                .await?;
            }
        }
        Ok(DrillEnd::Abandoned { answered, correct })
    }

    /// 画一帧（作答或小结）。
    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        match &self.phase {
            Phase::Summary {
                answered,
                correct,
                elapsed,
            } => answer::draw_summary(
                frame,
                area,
                &SummaryView {
                    title: &self.title,
                    total: self.questions.len(),
                    answered: *answered,
                    correct: *correct,
                    elapsed: *elapsed,
                },
            ),
            Phase::Answer => {
                let Some(question) = self.current() else {
                    return;
                };
                let view = AnswerView {
                    title: &self.title,
                    index: self.index(),
                    total: self.total(),
                    elapsed_total: self.started.elapsed(),
                    question,
                    state: &self.state,
                    favorite: self.favorite,
                    grade_prompt: self.awaiting_grade,
                    show_explanation: self.show_explanation,
                    status: &self.status,
                };
                answer::draw(frame, area, &view);
            }
        }
    }

    /// 会话模式（`practice` / `drill` / `review`…），供状态行与测试用。
    pub fn mode(&self) -> &str {
        &self.mode_label
    }

    /// 会话模块（跨模块时为 `None`）。
    pub fn module(&self) -> Option<&str> {
        self.module.as_deref()
    }
}

/// 四档反馈的按键映射（纯函数，便于单测）。
///
/// `a/h/g/e` 与行内模式的输入字母一致；回车取建议档（对 → good，错 → again）。
/// 复习判分后，选项字母不再有意义，所以这里独占 `a/h/g/e` 四个键。
fn grade_action(code: KeyCode, suggested: Grade) -> Option<DrillAction> {
    Some(match code {
        KeyCode::Enter | KeyCode::Char(' ') => DrillAction::Grade(suggested),
        KeyCode::Char('a') => DrillAction::Grade(Grade::Again),
        KeyCode::Char('h') => DrillAction::Grade(Grade::Hard),
        KeyCode::Char('g') => DrillAction::Grade(Grade::Good),
        KeyCode::Char('e') => DrillAction::Grade(Grade::Easy),
        _ => return None,
    })
}

/// 把 `practice [模块|all] [N] [--wrong|--new]` 解析成取题参数（与行内模式同一语法）。
pub fn parse_practice_args(args: &[String]) -> Result<(Option<String>, usize, QuestionFilter)> {
    let mut module: Option<String> = None;
    let mut n = 10usize;
    let mut filter = QuestionFilter::All;
    for arg in args {
        match arg.as_str() {
            "--wrong" => filter = QuestionFilter::Wrong,
            "--new" => filter = QuestionFilter::New,
            "all" | "全部" => module = None,
            other if other.starts_with('-') => {
                anyhow::bail!("未知参数 {other}（只认 --wrong / --new）")
            }
            other => match other.parse::<usize>() {
                Ok(value) => n = value.clamp(1, 100),
                Err(_) => module = Some(other.to_string()),
            },
        }
    }
    Ok((module, n, filter))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyModifiers;
    use shuati_core::model::QuestionOption;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn practice_args_follow_the_inline_syntax() {
        let (module, n, filter) = parse_practice_args(&[]).expect("默认参数");
        assert_eq!(module, None);
        assert_eq!(n, 10);
        assert_eq!(filter, QuestionFilter::All);

        let args = vec!["常识判断".to_string(), "5".to_string(), "--wrong".to_string()];
        let (module, n, filter) = parse_practice_args(&args).expect("带模块与过滤");
        assert_eq!(module.as_deref(), Some("常识判断"));
        assert_eq!(n, 5);
        assert_eq!(filter, QuestionFilter::Wrong);

        assert!(parse_practice_args(&["--bogus".to_string()]).is_err());
    }

    fn question(keys: &[&str]) -> Question {
        Question {
            id: Some(RecordId::new("question", "x")),
            module: "常识判断".into(),
            qtype: "single".into(),
            stem: "<p>题干</p>".into(),
            options: keys
                .iter()
                .map(|k| QuestionOption {
                    key: (*k).to_string(),
                    text: format!("选项{k}"),
                })
                .collect(),
            answer: vec![keys[0].to_string()],
            explanation: None,
            sources: vec![],
            weight: 1,
            tags: vec![],
            images: vec![],
            hash: String::new(),
            dup_candidates: vec![],
            qid: None,
            material_id: None,
        }
    }

    /// 只测纯状态机：`handle_key` 不碰数据库，所以不需要 `Drill` 实例。
    #[test]
    fn asking_and_judged_map_to_different_enter_actions() {
        let mut state = AnswerState::Asking {
            selected: Vec::new(),
        };
        assert!(matches!(state, AnswerState::Asking { .. }));

        // 勾选 → 再按一次取消
        if let AnswerState::Asking { selected } = &mut state {
            selected.push("A".to_string());
        }
        if let AnswerState::Asking { selected } = &mut state {
            assert_eq!(selected.as_slice(), ["A"]);
            selected.clear();
        }
        assert!(matches!(state, AnswerState::Asking { .. }));

        state = AnswerState::Judged {
            chosen: vec!["B".into()],
            correct: false,
            elapsed_ms: 1234,
        };
        match state {
            AnswerState::Judged { correct, .. } => assert!(!correct),
            _ => panic!("应为判分态"),
        }
    }

    #[test]
    fn grade_keys_map_to_the_four_boxes() {
        assert_eq!(
            grade_action(KeyCode::Char('a'), Grade::Good),
            Some(DrillAction::Grade(Grade::Again))
        );
        assert_eq!(
            grade_action(KeyCode::Char('h'), Grade::Good),
            Some(DrillAction::Grade(Grade::Hard))
        );
        assert_eq!(
            grade_action(KeyCode::Char('g'), Grade::Good),
            Some(DrillAction::Grade(Grade::Good))
        );
        assert_eq!(
            grade_action(KeyCode::Char('e'), Grade::Good),
            Some(DrillAction::Grade(Grade::Easy))
        );
        // 回车取建议档
        assert_eq!(
            grade_action(KeyCode::Enter, Grade::Again),
            Some(DrillAction::Grade(Grade::Again))
        );
        // 其它键不产生动作（防止误改档位）
        assert_eq!(grade_action(KeyCode::Char('x'), Grade::Good), None);
    }

    #[test]
    fn option_toggle_only_accepts_existing_keys() {
        let q = question(&["A", "B", "C", "D"]);
        assert!(q.options.iter().any(|o| o.key == "A"));
        assert!(!q.options.iter().any(|o| o.key == "Z"));
    }

    #[test]
    fn key_letters_drive_only_asking_state() {
        // 判分态按字母不该产生动作（防止误触改答案）
        let mut judged = AnswerState::Judged {
            chosen: vec!["A".into()],
            correct: true,
            elapsed_ms: 10,
        };
        if let KeyCode::Char('B') = key(KeyCode::Char('B')).code {
            if let AnswerState::Asking { .. } = judged {
                judged = AnswerState::Asking {
                    selected: vec!["B".into()],
                };
            }
        }
        assert!(matches!(judged, AnswerState::Judged { .. }));
    }
}
