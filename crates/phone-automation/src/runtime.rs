/// 通用任务运行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RuntimeState {
    #[default]
    Idle,
    Running,
    Paused,
    Stopped,
    Completed,
    Failed,
}

/// 非法状态转换。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeError {
    pub state: RuntimeState,
    pub operation: &'static str,
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot {} while task is {:?}", self.operation, self.state)
    }
}

impl std::error::Error for RuntimeError {}

/// 负责约束任务生命周期的轻量状态机。
#[derive(Debug, Clone, Copy, Default)]
pub struct TaskRuntime {
    state: RuntimeState,
}

impl TaskRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> RuntimeState {
        self.state
    }

    pub fn start(&mut self) -> Result<(), RuntimeError> {
        match self.state {
            RuntimeState::Idle | RuntimeState::Stopped | RuntimeState::Completed | RuntimeState::Failed => {
                self.state = RuntimeState::Running;
                Ok(())
            }
            state => Err(RuntimeError { state, operation: "start" }),
        }
    }

    pub fn pause(&mut self) -> Result<(), RuntimeError> {
        self.transition(RuntimeState::Running, RuntimeState::Paused, "pause")
    }

    pub fn resume(&mut self) -> Result<(), RuntimeError> {
        self.transition(RuntimeState::Paused, RuntimeState::Running, "resume")
    }

    pub fn stop(&mut self) -> Result<(), RuntimeError> {
        match self.state {
            RuntimeState::Running | RuntimeState::Paused => {
                self.state = RuntimeState::Stopped;
                Ok(())
            }
            state => Err(RuntimeError { state, operation: "stop" }),
        }
    }

    pub fn complete(&mut self) -> Result<(), RuntimeError> {
        self.transition(RuntimeState::Running, RuntimeState::Completed, "complete")
    }

    pub fn fail(&mut self) -> Result<(), RuntimeError> {
        match self.state {
            RuntimeState::Running | RuntimeState::Paused => {
                self.state = RuntimeState::Failed;
                Ok(())
            }
            state => Err(RuntimeError { state, operation: "fail" }),
        }
    }

    fn transition(
        &mut self,
        expected: RuntimeState,
        next: RuntimeState,
        operation: &'static str,
    ) -> Result<(), RuntimeError> {
        if self.state != expected {
            return Err(RuntimeError { state: self.state, operation });
        }
        self.state = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_start_pause_resume_and_stop() {
        let mut task = TaskRuntime::new();
        assert_eq!(task.state(), RuntimeState::Idle);
        task.start().unwrap();
        task.pause().unwrap();
        assert_eq!(task.state(), RuntimeState::Paused);
        task.resume().unwrap();
        task.stop().unwrap();
        assert_eq!(task.state(), RuntimeState::Stopped);
    }

    #[test]
    fn rejects_invalid_transitions() {
        let mut task = TaskRuntime::new();
        assert!(task.pause().is_err());
        assert!(task.complete().is_err());
        task.start().unwrap();
        task.complete().unwrap();
        assert_eq!(task.state(), RuntimeState::Completed);
    }

    #[test]
    fn can_restart_after_terminal_state() {
        let mut task = TaskRuntime::new();
        task.start().unwrap();
        task.stop().unwrap();
        task.start().unwrap();
        assert_eq!(task.state(), RuntimeState::Running);
    }
}
