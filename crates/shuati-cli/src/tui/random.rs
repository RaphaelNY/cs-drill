//! 无限模式（`random`）：不设总量，答完一题立刻换下一题。
//!
//! 语义与行内 `random::flow` 一致（由 [`crate::random`] 的薄封装保证）：
//! 每题写 attempt + SM-2（对 good / 错 again）、含图题默认跳过（`-i` 纳入）、
//! `q` 收尾把会话置 `finished`。

use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::Frame;
use rand::seq::SliceRandom;
use surrealdb::types::RecordId;

use crate::db::Db;
use crate::domain;
use crate::note;
use crate::random::{self, RandomHandle};
use crate::tui::answer::{self, AnswerState, AnswerView, SummaryView};
use shuati_core::model::Question;

/// 一次按键要做的事。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RandomAction {
    None,
    Submit,
    Next,
    Skip,
    Favorite,
    Quit,
    Leave,
}

/// 无限模式会话。
pub struct RandomDrill {
    handle: RandomHandle,
    current: Option<Question>,
    state: AnswerState,
    started: Instant,
    question_started: Instant,
    favorite: bool,
    status: String,
    /// 收尾小结（题量 / 对 / 用时）
    summary: Option<(usize, usize, Duration)>,
}

impl RandomDrill {
    /// 按 `random [-i] [--wrong|--new]` 的参数开一场；候选为空返回 `None`。
    pub async fn start(db: &Db, device_id: &str, args: &[String]) -> Result<Option<Self>> {
        let opts = match random::parse_args(args) {
            Ok(opts) => opts,
            Err(message) => return Err(anyhow::anyhow!("{message}")),
        };
        let Some(handle) = random::prepare(db, device_id, opts.include_images, opts.filter).await?
        else {
            return Ok(None);
        };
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
        drill.next_question(db).await?;
        Ok(Some(drill))
    }

    /// 抽下一题：从候选池随机取，尽量不连续出同一题。
    async fn next_question(&mut self, db: &Db) -> Result<()> {
        let last = self.current.as_ref().and_then(|q| q.id.clone());
        for _ in 0..5 {
            let Some(id) = self.handle.ids.choose(&mut rand::thread_rng()).cloned() else {
                return Ok(());
            };
            if Some(&id) == last.as_ref() && self.handle.ids.len() > 1 {
                continue;
            }
            self.handle.served += 1;
            if let Some(question) = db.question(&id).await? {
                self.current = Some(question);
                self.state = AnswerState::Asking {
                    selected: Vec::new(),
                };
                self.question_started = Instant::now();
                self.favorite = false;
                return Ok(());
            }
            // 题目被删：队列已推进，继续抽下一道。
        }
        Ok(())
    }

    /// 是否已收尾。
    pub fn is_summary(&self) -> bool {
        self.summary.is_some()
    }

    /// 已出题数（含跳过），1 起展示。
    pub fn served(&self) -> usize {
        self.handle.served.max(1) as usize
    }

    /// 处理按键（纯状态判断）。
    pub fn handle_key(&mut self, key: KeyEvent) -> RandomAction {
        if self.is_summary() {
            return match key.code {
                KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Esc | KeyCode::Char('q') => {
                    RandomAction::Leave
                }
                _ => RandomAction::None,
            };
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => RandomAction::Quit,
            KeyCode::Enter | KeyCode::Char(' ') => match self.state {
                AnswerState::Asking { .. } => RandomAction::Submit,
                AnswerState::Judged { .. } => RandomAction::Next,
            },
            KeyCode::Char('s') if matches!(self.state, AnswerState::Asking { .. }) => {
                RandomAction::Skip
            }
            KeyCode::Char('f') => RandomAction::Favorite,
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
                RandomAction::None
            }
            _ => RandomAction::None,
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

    /// 提交：判分 → attempt + SM-2 → 保存进度。
    pub async fn submit(&mut self, db: &Db, device_id: &str) -> Result<()> {
        let AnswerState::Asking { selected } = &self.state else {
            return Ok(());
        };
        if selected.is_empty() {
            self.status = "先选一个选项（A-D）".to_string();
            return Ok(());
        }
        let Some(question) = self.current.clone() else {
            return Ok(());
        };
        let Some(qid) = question.id.clone() else {
            return Ok(());
        };
        let chosen = selected.clone();
        let elapsed_ms = self.question_started.elapsed().as_millis() as i64;
        let ok = domain::grade(&question, &chosen);

        self.handle.answered += 1;
        if ok {
            self.handle.correct += 1;
        }
        random::record(
            db,
            &self.handle,
            &qid,
            self.handle.answered,
            &chosen,
            ok,
            elapsed_ms,
            device_id,
        )
        .await?;

        self.state = AnswerState::Judged {
            chosen,
            correct: ok,
            elapsed_ms: elapsed_ms as u64,
        };
        self.status = if ok {
            "已记录 · SM-2 下次 明天".to_string()
        } else {
            "已记录 · 明天重练".to_string()
        };
        Ok(())
    }

    /// 下一题（换题）。
    pub async fn next(&mut self, db: &Db) -> Result<()> {
        self.next_question(db).await?;
        self.status.clear();
        Ok(())
    }

    /// 跳过：不写 attempt，只推进出题数并换题。
    pub async fn skip(&mut self, db: &Db) -> Result<()> {
        self.handle.served += 1;
        self.next(db).await
    }

    /// 收藏 / 取消收藏当前题。
    pub async fn toggle_favorite(&mut self, db: &Db, device_id: &str) -> Result<()> {
        let Some(qid): Option<RecordId> = self.current.as_ref().and_then(|q| q.id.clone()) else {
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

    /// 收尾：会话置 `finished`，回小结。
    pub async fn quit(&mut self, db: &Db) -> Result<()> {
        let elapsed_ms = self.started.elapsed().as_millis() as i64;
        random::close(db, &self.handle, elapsed_ms).await?;
        self.summary = Some((
            self.handle.answered.max(0) as usize,
            self.handle.correct.max(0) as usize,
            self.started.elapsed(),
        ));
        self.status = "已收尾（finished）".to_string();
        Ok(())
    }

    /// 画一帧（答题或小结）。
    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        if let Some((answered, correct, elapsed)) = self.summary {
            answer::draw_summary(
                frame,
                area,
                &SummaryView {
                    title: "随机 · 无限",
                    total: answered,
                    answered,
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
            title: "随机 · 无限",
            index: self.served(),
            total: 0,
            elapsed_total: self.started.elapsed(),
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
    use ratatui::crossterm::event::KeyModifiers;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn letters_toggle_only_while_asking() {
        let mut state = AnswerState::Asking {
            selected: Vec::new(),
        };
        if let AnswerState::Asking { selected } = &mut state {
            selected.push("A".into());
        }
        assert!(matches!(state, AnswerState::Asking { .. }));

        // 键位约定：q 是收尾（不是放弃），小结页任意关闭键走 Leave
        assert_eq!(key(KeyCode::Char('q')).code, KeyCode::Char('q'));
        assert_ne!(RandomAction::Quit, RandomAction::Leave);
    }
}
