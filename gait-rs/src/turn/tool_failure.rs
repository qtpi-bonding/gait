//! Who asked for a tool call, and how its failure is marked on the Feedback.

use crate::types::{OutputPresentation, ToolError};

/// A tool's outcome as `caller` receives it from an in-process run: the model's own
/// call reads a `ToolError::Failed` as the result it carries.
pub(crate) fn for_caller(
    outcome: Result<serde_json::Value, ToolError>,
    caller: OutputPresentation,
) -> Result<serde_json::Value, ToolError> {
    match (outcome, caller) {
        (Err(ToolError::Failed { model, .. }), OutputPresentation::ModelPreview) => Ok(model),
        (outcome, _) => outcome,
    }
}

/// The caller an Impulse names. Absent or unknown means the model's own call.
pub(crate) fn caller_of(wire: i32) -> OutputPresentation {
    match gait_proto::gait::sandbox::v1::OutputPresentation::try_from(wire) {
        Ok(gait_proto::gait::sandbox::v1::OutputPresentation::CodemodeFull) => {
            OutputPresentation::CodemodeFull
        }
        _ => OutputPresentation::ModelPreview,
    }
}

/// `Feedback.is_error` of a failed call: a code-mode script must get the failure
/// as an error; the model's own call gets the error text as its result.
pub(crate) fn failed_flag(caller: OutputPresentation) -> Option<bool> {
    (caller == OutputPresentation::CodemodeFull).then_some(true)
}
