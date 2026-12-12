//! 汽水音乐页面分析与任务状态跟踪。
//!
//! 本 crate 只处理 OCR 文本，不负责模拟观看广告、点击广告或自动领取奖励。
//! 上层应用将现有 OCR 返回的文本传入 `QishuiAnalyzer`，再把分析结果交给
//! `TaskTracker`。

mod analyzer;
mod models;
mod tracker;

pub use analyzer::QishuiAnalyzer;
pub use models::{PageAnalysis, PageKind, TaskStatus};
pub use tracker::{TaskEvent, TaskSnapshot, TaskTracker};
