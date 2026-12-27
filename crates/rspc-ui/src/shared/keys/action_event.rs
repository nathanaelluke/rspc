use std::sync::Arc;

#[cfg(debug_assertions)]
use crate::config::keys::LogsActions;
use crate::{
    config::keys::{CommonAction, GlobalAction, GxActions, QueueActions},
    shared::keys::actions::Actions,
};

#[derive(Debug)]
pub struct ActionEvent {
    pub actions: Arc<Vec<Actions>>,
    already_handled: bool,
}

impl From<Arc<Vec<Actions>>> for ActionEvent {
    fn from(value: Arc<Vec<Actions>>) -> Self {
        Self {
            actions: value,
            already_handled: false,
        }
    }
}

impl ActionEvent {
    pub fn abandon(&mut self) {
        self.already_handled = false;
    }

    pub fn claim_global(&mut self) -> Option<&GlobalAction> {
        self.claim(Actions::as_global)
    }

    pub fn claim_common(&mut self) -> Option<&CommonAction> {
        self.claim(Actions::as_common)
    }

    pub fn claim_queue(&mut self) -> Option<&QueueActions> {
        self.claim(Actions::as_queue)
    }

    pub fn claim_gx(&mut self) -> Option<&GxActions> {
        self.claim(Actions::as_gx)
    }

    #[cfg(debug_assertions)]
    pub fn claim_logs(&mut self) -> Option<&LogsActions> {
        self.claim(Actions::as_logs)
    }

    fn claim<T>(&mut self, of_kind: impl Fn(&Actions) -> Option<&T>) -> Option<&T> {
        if self.already_handled {
            return None;
        }
        let action = self.actions.iter().find_map(of_kind);
        self.already_handled = action.is_some();
        action
    }
}
