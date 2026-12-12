//! Shared task-panel state, kept separate from the GPUI view.

#[derive(Default)]
pub struct TaskPanelState {
    status: String,
    logs: Vec<String>,
}

impl TaskPanelState {
    const MAX_LOG_ENTRIES: usize = 200;

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn logs(&self) -> &[String] {
        &self.logs
    }

    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
    }

    pub fn push_log(&mut self, entry: impl Into<String>) {
        self.logs.push(entry.into());
        self.trim_logs();
    }

    pub fn push_logs<I, S>(&mut self, entries: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.logs.extend(entries.into_iter().map(Into::into));
        self.trim_logs();
    }

    fn trim_logs(&mut self) {
        let excess = self.logs.len().saturating_sub(Self::MAX_LOG_ENTRIES);
        if excess > 0 {
            self.logs.drain(0..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TaskPanelState;

    #[test]
    fn keeps_only_the_newest_log_entries() {
        let mut panel = TaskPanelState::default();
        panel.push_logs((0..205).map(|n| n.to_string()));
        assert_eq!(panel.logs().len(), 200);
        assert_eq!(panel.logs().first().map(String::as_str), Some("5"));
        assert_eq!(panel.logs().last().map(String::as_str), Some("204"));
    }
}
