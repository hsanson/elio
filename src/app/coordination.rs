use super::App;
use crate::coordination::{
    client::{Client, Notice},
    protocol::{Capability, Hello},
};

pub(crate) struct CoordinationState {
    client: Client,
}

impl App {
    pub(crate) fn enable_coordination(&mut self) {
        self.coordination = Some(CoordinationState {
            client: Client::new(Hello {
                client_name: "elio".into(),
                capabilities: [Capability::Events].into_iter().collect(),
            }),
        });
    }

    pub(crate) fn process_coordination_notifications(&mut self) -> bool {
        let mut changed = false;
        while let Some(notice) = self
            .coordination
            .as_ref()
            .and_then(|state| state.client.try_recv())
        {
            match notice {
                Notice::Ready(ready) if ready.reconciliation_required => {
                    let _ = self.queue_directory_reload(true);
                    changed = true;
                }
                Notice::VerifiedEvent(_) | Notice::Reconciliation(_) | Notice::Disconnected(_) => {
                    // ponytail: reload the active view for each peer event; path-scoped remapping replaces this when needed.
                    let _ = self.queue_directory_reload(true);
                    changed = true;
                }
                Notice::Error(error) => {
                    self.status = format!("Coordination: {}", error.message);
                    changed = true;
                }
                _ => {}
            }
        }
        changed
    }
}
