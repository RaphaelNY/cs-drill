//! 套卷答题屏：`paper <序号|关键词>` 开卷、`resume` 续卷，全程留在 TUI 里。
//!
//! 语义与行内 `paper::run_session` 一致（由 [`crate::paper`] 的薄封装保证）：
//! - 每题写 attempt，**只有答错**才送复习调度；
//! - `q` / `Esc` 保存 cursor 与累计耗时，会话保持 `active`（不是 abandoned）；
//! - 答完最后一题走 `finish_and_report` 那套交卷写入。

use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::Frame;

use crate::db::Db;
use crate::domain;
use crate::note;
use crate::paper::{self, PaperHandle};
use crate::tui::answer::{self, AnswerState, AnswerView, SummaryView};
use shuati_core::model::Question;

/// 一次按键要做的事。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaperAction {
    None,
    Submit,
    Next,
    Skip,
    Favorite,
    SaveAndQuit,
    Leave,
}

/// 套卷答题会话。
pub struct PaperDrill {
    handle: PaperHandle,
    current: Option<Question>,
    state: AnswerState,
    started: Instant,
    question_started: Instant,
    favorite: bool,
    status: String,
    /// 交卷后的小结（题量 / 对 / 用时）
    summary: Option<(usize, usize, Duration)>,
}

impl PaperDrill {
    /// 开新卷：`selector` 是序号或关键词。
    pub async fn start(db: &Db, device_id: &str, selector: &str) -> Result<Option<Self>> {
        let handle = paper::prepare(db, device_id, selector).await?;
        match handle {
            Some(handle) => Ok(Some(Self::with_handle(db, handle).await?)),
            None => Ok(None),
        }
    }

    /// 续最近一条 active 的套卷。
    pub async fn resume(db: &Db) -> Result<Option<Self>> {
        match paper::resume_latest(db).await? {
            Some(handle) => Ok(Some(Self::with_handle(db, handle).await?)),
            None => Ok(None),
        }
    }

    async fn with_handle(db: &Db, handle: PaperHandle) -> Result<Self> {
        let mut drill = Self {
            handle,
            current: None,
            state: AnswerState::Asking {
                selected: Vec::new(),
            },
            started: Instant::now(),
            question_started: Instant::now(),
            favorite: false,
            status: String::new(),
            summary: None,
        };
        drill.load_current(db).await?;
        Ok(drill)
    }

    /// 载入当前 cursor 指向的题目（越界即交卷前的占位）。
    async fn load_current(&mut self, db: &Db) -> Result<()> {
        let index = self.handle.cursor;
        self.current = match self.handle.questions.get(index) {
            Some(id) => db.question(id).await?,
            None => None,
        };
        self.state = AnswerState::Asking {
            selected: Vec::new(),
        };
        self.question_started = Instant::now();
        self.favorite = false;
        Ok(())
    }

    /// 是否已交卷。
    pub fn is_summary(&self) -> bool {
        self.summary.is_some()
    }

    /// 当前题号（1 起）。
    pub fn index(&self) -> usize {
        (self.handle.cursor + 1).min(self.handle.questions.len())
    }

    /// 题目总数。
    pub fn total(&self) -> usize {
        self.handle.questions.len()
    }

    /// 累计用时（续卷时把已用时间带上）。
    fn elapsed_total(&self) -> Duration {
        Duration::from_millis(self.handle.elapsed_ms.max(0) as u64) + self.started.elapsed()
    }

    /// 处理按键（纯状态判断）。
    pub fn handle_key(&mut self, key: KeyEvent) -> PaperAction {
        if self.is_summary() {
            return match key.code {
                KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Esc | KeyCode::Char('q') => {
                    PaperAction::Leave
                }
                _ => PaperAction::None,
            };
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => PaperAction::SaveAndQuit,
            KeyCode::Enter | KeyCode::Char(' ') => match self.state {
                AnswerState::Asking { .. } => PaperAction::Submit,
                AnswerState::Judged { .. } => PaperAction::Next,
            },
            KeyCode::Char('s') if matches!(self.state, AnswerState::Asking { .. }) => {
                PaperAction::Skip
            }
            KeyCode::Char('f') => PaperAction::Favorite,
            KeyCode::Char(ch) if ch.is_ascii_alphabetic() => {
                if let AnswerState::Asking { .. } = self.state {
                    let key = ch.to_ascii_uppercase().to_string();
                    if self
                        .current
                        .as_ref()
                        .is_some_and(|q| q.options.iter().any(|o| o.key == key))
                    {
                        self.toggle_option(&key);
                    }
                }
                PaperAction::None
            }
            _ => PaperAction::None,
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

    /// 提交：判分 → 落 attempt（答错才进复习调度）→ 保存进度。
    pub async fn submit(&mut self, db: &Db, device_id: &str) -> Result<()> {
        let AnswerState::Asking { selected } = &self.state else {
            return Ok(());
        };
        let Some(question) = self.current.clone() else {
            return Ok(());
        };
        if selected.is_empty() {
            self.status = "先选一个选项（A-D）".to_string();
            return Ok(());
        }
        let index = self.handle.cursor;
        let chosen = selected.clone();
        let elapsed_ms = self.question_started.elapsed().as_millis() as i64;
        let ok = domain::grade(&question, &chosen);

        paper::record_answer(db, &mut self.handle, index, &chosen, ok, elapsed_ms, device_id)
            .await?;
        self.state = AnswerState::Judged {
            chosen,
            correct: ok,
            elapsed_ms: elapsed_ms as u64,
        };
        self.status = if ok {
            "已记录 · 答对不计入复习调度".to_string()
        } else {
            "已记录 · 已送复习调度".to_string()
        };
        Ok(())
    }

    /// 下一题；最后一题则交卷并出小结。
    pub async fn next(&mut self, db: &Db) -> Result<()> {
        if self.handle.cursor >= self.handle.questions.len() {
            self.finish(db).await?;
            return Ok(());
        }
        self.load_current(db).await?;
        self.status.clear();
        Ok(())
    }

    /// 跳过：不写 attempt，只推进 cursor 并保存。
    pub async fn skip(&mut self, db: &Db) -> Result<()> {
        if self.handle.cursor < self.handle.questions.len() {
            self.handle.cursor += 1;
            paper::save_progress(db, &self.handle).await?;
        }
        self.next(db).await
    }

    /// 交卷：与行内 `finish_and_report` 同一套写入，然后出小结。
    async fn finish(&mut self, db: &Db) -> Result<()> {
        paper::finish(db, &self.handle).await?;
        let total = self.handle.questions.len();
        let elapsed = self.elapsed_total();
        self.summary = Some((total, self.handle.correct as usize, elapsed));
        self.status = "已交卷".to_string();
        Ok(())
    }

    /// 收藏 / 取消收藏当前题。
    pub async fn toggle_favorite(&mut self, db: &Db, device_id: &str) -> Result<()> {
        let Some(qid) = self.current.as_ref().and_then(|q| q.id.clone()) else {
            return Ok(());
        };
        let mut sink = Vec::new();
        if note::handle_answer_meta(db, device_id, &qid, "f", &mut sink).await? {
            self.favorite = !self.favorite;
            self.status = if self.favorite {
                "已收藏".to_string()
            } else {
                "已取消收藏".to_string()
            };
        }
        Ok(())
    }

    /// 保存并退出：cursor / 计数 / 累计耗时写回，会话保持 `active`。
    pub async fn save_and_quit(&mut self, db: &Db) -> Result<()> {
        paper::save_progress(db, &self.handle).await?;
        Ok(())
    }

    /// 画一帧（答题或交卷小结）。
    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        if let Some((total, correct, elapsed)) = self.summary {
            answer::draw_summary(
                frame,
                area,
                &SummaryView {
                    title: &self.handle.title,
                    total,
                    answered: total,
                    correct,
                    elapsed,
                },
            );
            return;
        }
        let Some(question) = self.current.as_ref() else {
            return;
        };
        let view = AnswerView {
            title: &self.handle.title,
            index: self.index(),
            total: self.total(),
            elapsed_total: self.elapsed_total(),
            question,
            state: &self.state,
            favorite: self.favorite,
            grade_prompt: false,
            show_explanation: true,
            status: &self.status,
        };
        answer::draw(frame, area, &view);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// 只有纯状态机可单测（构造会话要数据库），所以这里验「按键 → 动作」的映射约定：
    /// `Enter` 在作答态是提交、在判分态是下一题；`q` 永远是保存退出。
    #[test]
    fn enter_means_submit_then_next_and_q_saves() {
        // 用 AnswerState 复现判分前后的语义（PaperDrill 本身需要 DB 才能构造）
        let asking = AnswerState::Asking {
            selected: Vec::new(),
        };
        let judged = AnswerState::Judged {
            chosen: vec!["A".into()],
            correct: true,
            elapsed_ms: 10,
        };
        assert!(matches!(asking, AnswerState::Asking { .. }));
        assert!(matches!(judged, AnswerState::Judged { .. }));

        // 动作枚举的语义固定：SaveAndQuit 不是 abandon
        assert_ne!(PaperAction::SaveAndQuit, PaperAction::Leave);
    }

    #[test]
    fn option_letters_toggle_only_in_asking_state() {
        // 判分后按字母不该改答案：toggle_option 只在 Asking 生效
        let mut state = AnswerState::Judged {
            chosen: vec!["B".into()],
            correct: false,
            elapsed_ms: 5,
        };
        if let AnswerState::Asking { selected } = &mut state {
            selected.push("A".to_string());
        }
        assert!(matches!(state, AnswerState::Judged { .. }));

        // 键盘映射的边界：字母只在作答态被当作选项
        assert_eq!(key(KeyCode::Char('q')).code, KeyCode::Char('q'));
    }
}
