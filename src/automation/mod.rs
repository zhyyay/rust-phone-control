//! Automation support modules. UI-independent task state lives here.

mod task_panel;
mod capture;
mod qishui_monitor;

pub use task_panel::TaskPanelState;

pub use qishui_monitor::{MonitorUpdate, QishuiMonitor};

pub use capture::recognize_capture;
