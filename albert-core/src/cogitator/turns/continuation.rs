use octo_core::Envelope;

use crate::{
    confirmations::native::NativeApprovalContinuation, confirmations::ConfirmationContinuation,
    credentials::CredentialContinuation, service::session::SessionService,
};

pub(super) enum TurnContinuation {
    Credential(String),
    Confirmation(String),
    NativeApproval(String),
}
impl TurnContinuation {
    pub fn from_envelope(incoming: &Envelope) -> Option<Self> {
        if let Some(receipt) = incoming.context.get::<CredentialContinuation>() {
            return Some(Self::Credential(receipt.id.clone()));
        }
        if let Some(receipt) = incoming.context.get::<NativeApprovalContinuation>() {
            return Some(Self::NativeApproval(receipt.id.clone()));
        }
        incoming
            .context
            .get::<ConfirmationContinuation>()
            .map(|receipt| Self::Confirmation(receipt.id.clone()))
    }
    pub fn pending(&self, service: &SessionService) -> bool {
        match self {
            Self::Credential(id) => service.credentials().notification_pending(id),
            Self::Confirmation(id) => service.confirmations().notification_pending(id),
            Self::NativeApproval(id) => service.confirmations().native.pending(id),
        }
    }
    pub fn schedule(self, service: &SessionService, start: impl FnOnce()) -> bool {
        match self {
            Self::Credential(id) => service.credentials().schedule_notification(&id, start),
            Self::Confirmation(id) => service.confirmations().schedule_notification(&id, start),
            Self::NativeApproval(id) => service.confirmations().native.schedule(&id, start),
        }
    }
}
