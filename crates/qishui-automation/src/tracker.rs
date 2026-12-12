use crate::{PageAnalysis, PageKind, TaskStatus};

/// 页面分析发生变化时产生的事件，供主程序写入右侧操作日志。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEvent {
    PageChanged { from: PageKind, to: PageKind },
    StatusChanged { from: TaskStatus, to: TaskStatus },
    CoinBalanceChanged { from: Option<u64>, to: u64 },
}

/// 当前任务跟踪快照。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskSnapshot {
    pub page: PageKind,
    pub status: TaskStatus,
    pub coin_balance: Option<u64>,
    pub last_analysis: Option<PageAnalysis>,
}

impl Default for TaskSnapshot {
    fn default() -> Self {
        Self {
            page: PageKind::Unknown,
            status: TaskStatus::Unknown,
            coin_balance: None,
            last_analysis: None,
        }
    }
}

/// 将连续 OCR 分析结果整理成稳定状态和变化事件。
#[derive(Debug, Default)]
pub struct TaskTracker {
    snapshot: TaskSnapshot,
}

impl TaskTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> &TaskSnapshot {
        &self.snapshot
    }

    pub fn update(&mut self, analysis: PageAnalysis) -> Vec<TaskEvent> {
        let mut events = Vec::new();

        if analysis.page != PageKind::Unknown && analysis.page != self.snapshot.page {
            events.push(TaskEvent::PageChanged {
                from: self.snapshot.page,
                to: analysis.page,
            });
            self.snapshot.page = analysis.page;
        }

        if analysis.task_status != TaskStatus::Unknown
            && analysis.task_status != self.snapshot.status
        {
            events.push(TaskEvent::StatusChanged {
                from: self.snapshot.status,
                to: analysis.task_status,
            });
            self.snapshot.status = analysis.task_status;
        }

        if let Some(balance) = analysis.coin_balance {
            if self.snapshot.coin_balance != Some(balance) {
                events.push(TaskEvent::CoinBalanceChanged {
                    from: self.snapshot.coin_balance,
                    to: balance,
                });
                self.snapshot.coin_balance = Some(balance);
            }
        }

        self.snapshot.last_analysis = Some(analysis);
        events
    }

    pub fn reset(&mut self) {
        self.snapshot = TaskSnapshot::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QishuiAnalyzer;

    #[test]
    fn emits_events_only_when_observed_state_changes() {
        let analyzer = QishuiAnalyzer::new();
        let mut tracker = TaskTracker::new();

        let first = tracker.update(analyzer.analyze("任务中心\n每日任务"));
        assert_eq!(first.len(), 2);

        let repeated = tracker.update(analyzer.analyze("任务中心\n每日任务"));
        assert!(repeated.is_empty());

        let next = tracker.update(analyzer.analyze("看广告得金币 去完成"));
        assert_eq!(next.len(), 2);
    }

    #[test]
    fn records_coin_balance_changes() {
        let analyzer = QishuiAnalyzer::new();
        let mut tracker = TaskTracker::new();
        tracker.update(analyzer.analyze("金币余额 100"));
        let events = tracker.update(analyzer.analyze("金币余额 120"));
        assert!(events.iter().any(|event| matches!(
            event,
            TaskEvent::CoinBalanceChanged { from: Some(100), to: 120 }
        )));
        assert_eq!(tracker.snapshot().coin_balance, Some(120));
    }

    #[test]
    fn reset_clears_state() {
        let mut tracker = TaskTracker::new();
        tracker.update(QishuiAnalyzer::new().analyze("任务中心"));
        tracker.reset();
        assert_eq!(tracker.snapshot().page, PageKind::Unknown);
    }
}
