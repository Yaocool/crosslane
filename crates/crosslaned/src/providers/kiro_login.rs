//! Short-lived progress for manual Kiro device logins. The task registry never
//! owns OIDC secrets. Only the polling future can exchange a grant or save it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crosslane_ipc::protocol::{AccountSummary, RpcError};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub struct KiroLogins {
    tasks: Mutex<HashMap<String, Arc<Login>>>,
    #[cfg(test)]
    pub test_endpoint: std::sync::OnceLock<String>,
}

pub struct Login {
    pub id: String,
    pub cancelled: CancellationToken,
    phase: Mutex<Phase>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Phase {
    Pending,
    SelectingProfile {
        profiles: Vec<String>,
        #[serde(skip)]
        reply: oneshot::Sender<String>,
    },
    ConfirmEmail {
        user_id: String,
        #[serde(skip)]
        reply: oneshot::Sender<String>,
    },
    Saving,
    Authorized {
        account: AccountSummary,
    },
    Failed {
        error: String,
    },
    Expired,
    Denied,
    Cancelled,
}

impl KiroLogins {
    pub fn create(&self, shutdown: &CancellationToken) -> Result<Arc<Login>, RpcError> {
        let mut tasks = self.tasks.lock().unwrap();
        if tasks.len() >= 64 {
            return Err(RpcError::bad_params("too many Kiro device login tasks"));
        }
        let task = Arc::new(Login {
            id: format!("login_{}", uuid::Uuid::new_v4().simple()),
            cancelled: shutdown.child_token(),
            phase: Mutex::new(Phase::Pending),
        });
        tasks.insert(task.id.clone(), task.clone());
        Ok(task)
    }

    pub fn get(&self, id: &str) -> Result<Arc<Login>, RpcError> {
        self.tasks
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| RpcError::bad_params("unknown or expired Kiro device login"))
    }

    pub fn remove(&self, id: &str) {
        self.tasks.lock().unwrap().remove(id);
    }
}

impl Login {
    pub fn status(&self) -> Value {
        let mut view = json!(&*self.phase.lock().unwrap());
        view["id"] = json!(self.id);
        view["provider_id"] = json!("kiro");
        view
    }

    pub fn cancel(&self) -> Value {
        {
            let mut phase = self.phase.lock().unwrap();
            // Once the account transaction starts, let it finish. Never
            // acknowledge cancellation for an account that could be saved.
            if matches!(
                *phase,
                Phase::Pending | Phase::SelectingProfile { .. } | Phase::ConfirmEmail { .. }
            ) {
                self.cancelled.cancel();
                *phase = Phase::Cancelled;
            }
        }
        self.status()
    }

    pub fn set(&self, next: Phase) -> bool {
        let mut phase = self.phase.lock().unwrap();
        if matches!(*phase, Phase::Cancelled)
            || (self.cancelled.is_cancelled() && !matches!(*phase, Phase::Saving))
        {
            return false;
        }
        *phase = next;
        true
    }

    pub async fn ask(
        &self,
        prompt: impl FnOnce(oneshot::Sender<String>) -> Phase,
    ) -> Result<String, RpcError> {
        let (reply, answer) = oneshot::channel();
        self.set(prompt(reply));
        answer
            .await
            .map_err(|_| RpcError::bad_params("Kiro device login cancelled"))
    }

    pub fn confirm(
        &self,
        profile_arn: Option<String>,
        email: Option<String>,
    ) -> Result<(), RpcError> {
        let mut phase = self.phase.lock().unwrap();
        let choice = match (&*phase, profile_arn, email) {
            (Phase::SelectingProfile { profiles, .. }, Some(arn), None)
                if profiles.contains(&arn) =>
            {
                arn
            }
            (Phase::ConfirmEmail { .. }, None, Some(email)) => email,
            _ => {
                return Err(RpcError::bad_params(
                    "invalid choice for this Kiro login task",
                ))
            }
        };
        match std::mem::replace(&mut *phase, Phase::Pending) {
            Phase::SelectingProfile { reply, .. } | Phase::ConfirmEmail { reply, .. } => reply
                .send(choice)
                .map_err(|_| RpcError::bad_params("Kiro device login has ended")),
            _ => unreachable!(),
        }
    }
}
