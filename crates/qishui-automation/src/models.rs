/// 汽水音乐当前页面类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PageKind {
    #[default]
    Unknown,
    Idle,
    Home,
    TaskCenter,
    AdTaskAvailable,
    AdInProgress,
    AdPlaying,
    LiveRoom,
    RewardPopup,
    RewardSuccessPopup,
    RewardActionPopup,
    ContinueWatchingPopup,
    RewardAvailable,
    Completed,
    DailyLimitReached,
}

/// 当前任务状态。状态仅用于展示和记录，不触发任何页面操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskStatus {
    #[default]
    Unknown,
    NotStarted,
    WaitingForUser,
    InProgress,
    AwaitingUserConfirmation,
    Completed,
    DailyLimitReached,
}

/// 一次 OCR 文本分析结果。
#[derive(Debug, Clone, PartialEq)]
pub struct PageAnalysis {
    pub page: PageKind,
    pub task_status: TaskStatus,
    pub coin_balance: Option<u64>,
    pub evidence: Vec<String>,
    pub confidence: f32,
    /// true 表示需要用户自行检查页面并确认，不代表程序会点击。
    pub requires_user_confirmation: bool,
}

impl Default for PageAnalysis {
    fn default() -> Self {
        Self {
            page: PageKind::Unknown,
            task_status: TaskStatus::Unknown,
            coin_balance: None,
            evidence: Vec::new(),
            confidence: 0.0,
            requires_user_confirmation: false,
        }
    }
}
