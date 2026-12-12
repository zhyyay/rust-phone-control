/// 等待用户确认的操作描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionRequest {
    pub id: u64,
    pub summary: String,
}

/// 用户对待确认操作作出的决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approved { request_id: u64 },
    Rejected { request_id: u64 },
}

/// 一次只保留一个待确认操作；决定只能消费一次。
#[derive(Debug, Default)]
pub struct ApprovalGate {
    pending: Option<ActionRequest>,
    decision: Option<ApprovalDecision>,
}

impl ApprovalGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending(&self) -> Option<&ActionRequest> {
        self.pending.as_ref()
    }

    pub fn submit(&mut self, request: ActionRequest) -> Result<(), &'static str> {
        if self.pending.is_some() || self.decision.is_some() {
            return Err("an action is already awaiting a user decision");
        }
        self.pending = Some(request);
        Ok(())
    }

    pub fn approve(&mut self, request_id: u64) -> Result<(), &'static str> {
        self.decide(request_id, true)
    }

    pub fn reject(&mut self, request_id: u64) -> Result<(), &'static str> {
        self.decide(request_id, false)
    }

    /// 取出并清除用户决定；重复读取不会再次返回同一决定。
    pub fn take_decision(&mut self) -> Option<ApprovalDecision> {
        let decision = self.decision.take();
        if decision.is_some() {
            self.pending = None;
        }
        decision
    }

    fn decide(&mut self, request_id: u64, approved: bool) -> Result<(), &'static str> {
        let Some(request) = self.pending.as_ref() else {
            return Err("there is no pending action");
        };
        if request.id != request_id {
            return Err("request id does not match the pending action");
        }
        self.decision = Some(if approved {
            ApprovalDecision::Approved { request_id }
        } else {
            ApprovalDecision::Rejected { request_id }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_matching_user_approval_and_consumes_it_once() {
        let mut gate = ApprovalGate::new();
        gate.submit(ActionRequest { id: 7, summary: "请确认此操作".into() }).unwrap();
        assert!(gate.approve(8).is_err());
        gate.approve(7).unwrap();
        assert_eq!(gate.take_decision(), Some(ApprovalDecision::Approved { request_id: 7 }));
        assert_eq!(gate.take_decision(), None);
        assert!(gate.pending().is_none());
    }

    #[test]
    fn rejection_is_also_consumed_once() {
        let mut gate = ApprovalGate::new();
        gate.submit(ActionRequest { id: 9, summary: "请确认".into() }).unwrap();
        gate.reject(9).unwrap();
        assert_eq!(gate.take_decision(), Some(ApprovalDecision::Rejected { request_id: 9 }));
        assert!(gate.submit(ActionRequest { id: 10, summary: "下一项".into() }).is_ok());
    }

    #[test]
    fn does_not_accept_multiple_pending_requests() {
        let mut gate = ApprovalGate::new();
        gate.submit(ActionRequest { id: 1, summary: "第一项".into() }).unwrap();
        assert!(gate.submit(ActionRequest { id: 2, summary: "第二项".into() }).is_err());
    }
}
