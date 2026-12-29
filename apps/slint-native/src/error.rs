// SPDX-License-Identifier: AGPL-3.0-only
//! A failure in a shape the windows can branch on: `bridge::BridgeError` of
//! the Tauri shell, kept so the reused modules keep their signatures.

use voltget_app_api::CoreApiError;

#[derive(Debug, Clone)]
pub struct UiError {
    pub kind: &'static str,
    pub message: String,
}

impl std::fmt::Display for UiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl From<CoreApiError> for UiError {
    fn from(e: CoreApiError) -> Self {
        let kind = match &e {
            CoreApiError::UnknownDownload(_) => "unknown_download",
            CoreApiError::InvalidTransition { .. } => "invalid_transition",
            CoreApiError::InvalidRequest(_) => "invalid_request",
            CoreApiError::Store(_) => "store",
            CoreApiError::Engine(_) => "engine",
            CoreApiError::AwaitingConfirmation(_) => "awaiting_confirmation",
            CoreApiError::FilesInUse(_) => "files_in_use",
        };
        Self { kind, message: e.to_string() }
    }
}
