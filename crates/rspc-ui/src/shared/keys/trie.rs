use std::{collections::HashMap, sync::Arc};

use itertools::Itertools;

use crate::{
    config::keys::{CommonAction, Key, KeyConfig},
    shared::keys::actions::Actions,
    ui::input::InputModeDiscriminants,
};

#[derive(Debug, Default)]
pub(super) struct KeyTreeNode {
    children: HashMap<Key, KeyTreeNode>,
    actions: Arc<Vec<Actions>>,
}

fn is_insert_mode_action(action: &CommonAction) -> bool {
    matches!(action, CommonAction::Close | CommonAction::Confirm)
}

impl KeyTreeNode {
    pub fn build_trie(cfg: &KeyConfig, mode: InputModeDiscriminants) -> Self {
        let mut root = KeyTreeNode::default();
        let normal = matches!(mode, InputModeDiscriminants::Normal);

        for (keys, action) in &cfg.navigation {
            if normal || is_insert_mode_action(action) {
                root.insert(&keys.0, Actions::Common(action.clone()));
            }
        }

        if normal {
            for (keys, action) in &cfg.global {
                root.insert(&keys.0, Actions::Global(action.clone()));
            }
            for (keys, action) in &cfg.queue {
                root.insert(&keys.0, Actions::Queue(*action));
            }
            for (keys, action) in &cfg.gx {
                root.insert(&keys.0, Actions::Gx(*action));
            }
            #[cfg(debug_assertions)]
            for (keys, action) in &cfg.logs {
                root.insert(&keys.0, Actions::Logs(*action));
            }
        }

        root
    }

    pub fn get(&self, key: &Key) -> Option<&KeyTreeNode> {
        self.children.get(key)
    }

    pub fn is_empty(&self) -> bool {
        self.children.is_empty()
    }

    pub fn action(&self) -> &Arc<Vec<Actions>> {
        &self.actions
    }

    fn insert(&mut self, keys: &[Key], action: Actions) {
        let mut node = self;
        for key in keys {
            node = node.children.entry(*key).or_default();
        }

        if !node.actions.is_empty() {
            // Expected, the default config binds some keys more than once
            log::debug!(
                actions:? = node.actions,
                action:?,
                seq = keys.iter().map(|k| k.to_string()).join("").as_str();
                "Multiple existing actions for key sequence"
            );
        }

        // Insert action to the final node in sequence.
        if let Some(actions) = Arc::get_mut(&mut node.actions) {
            actions.push(action);
        } else {
            // This should never happen since the trie is built from scratch on
            // initialization.
            log::warn!(
                seq = keys.iter().map(|k| k.to_string()).join("").as_str();
                "Failed to insert action for key sequence",
            );
        }
    }
}
