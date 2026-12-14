//! Automation support modules. UI-independent task state lives here.

mod task_panel;
mod ocr_click;
mod ocr_pointer;
mod task_config;
mod capture;
mod qishui_monitor;
mod task_runner;
mod task_scheduler;
mod task_history;
mod qishui_flow;
mod qishui_browse;
mod qishui_tasks;
#[cfg(windows)]
mod pointer;

pub use task_panel::{TaskFailureStage, TaskPanelState};
pub use ocr_click::{ClickProposal, OcrClickConfirmation, propose_qishui_entry_target, propose_text_target, propose_reward_success_close_x, select_qishui_pointer_target};
pub use ocr_pointer::{plan_pointer_move_to_text, plan_pointer_move_to_text_left};
#[cfg(windows)]
pub use ocr_pointer::execute_pointer_move;
#[cfg(windows)]
pub use ocr_click::execute_confirmed_click;
pub use task_config::TaskConfig;

pub use qishui_monitor::{HomeMetrics, MonitorUpdate, QishuiMonitor};

pub use capture::{recognize_capture, recognize_capture_with_options, recognize_frame, recognize_frame_with_options};

pub use task_runner::{TaskFrameResult, TaskRunner};
pub use task_scheduler::TaskScheduler;

pub use task_history::{TaskHistoryRecord, TaskHistoryStore};

#[cfg(windows)]
pub use pointer::{CursorDetection, detect_cursor_in_file, detect_cursor_in_file_near, detect_cursor_in_rgb_image, detect_cursor_in_rgb_image_near};

pub use qishui_flow::{plan_qishui_action, plan_qishui_sign_in_action, qishui_final_countdown_active, qishui_scan_interval_ms, QishuiAction, QishuiActionKind, QishuiAdState};
pub use qishui_browse::{detect_browse_countdown, parse_daily_browse_progress, BrowseAction, BrowseCountdown, BrowsePhase, DailyBrowseProgress, QishuiBrowseFlow, QISHUI_BROWSE_DAILY_LIMIT, QISHUI_BROWSE_SCROLL_INTERVAL_MS};

pub use qishui_tasks::{plan_check_in_task, plan_claim_duration_task, QishuiObservation, QishuiTaskKind};
