//! 通用手机任务运行状态与人工确认原语。
//!
//! 本 crate 不直接操作屏幕、不注入鼠标/键盘事件，也不执行具体 App 操作。
//! UI 层负责展示任务状态，并在用户明确确认后调用已有的手动控制能力。

mod approval;
mod debug;
mod runtime;

pub use approval::{ApprovalDecision, ApprovalGate, ActionRequest};
pub use debug::{CoordinateTransform, DebugArtifactStore, FrameDiagnostics, OcrTextBox, sanitize_task_name};
pub use runtime::{RuntimeError, RuntimeState, TaskRuntime};
