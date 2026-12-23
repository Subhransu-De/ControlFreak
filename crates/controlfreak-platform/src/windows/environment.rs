#![forbid(unsafe_code)]

use controlfreak_core::PlatformError;
use windows::Win32::System::RemoteDesktop::{WTS_SESSIONSTATE_UNLOCK, WTSActive};

use super::sys::session::{self, ApiError};

pub(super) fn ensure_interactive_input_desktop(operation: &str) -> Result<(), PlatformError> {
    let session = session::current().map_err(environment_api_error)?;
    if session.connection != WTSActive {
        return Err(environment_error(
            operation,
            "the Windows session is disconnected or inactive",
        ));
    }
    if u32::try_from(session.flags).ok() != Some(WTS_SESSIONSTATE_UNLOCK) {
        return Err(environment_error(
            operation,
            "the Windows session is locked",
        ));
    }

    let desktop_name = session::input_desktop_name().map_err(environment_api_error)?;
    if !desktop_name.eq_ignore_ascii_case("Default") {
        return Err(environment_error(
            operation,
            format!(
                "the active input desktop is {desktop_name:?}, not the expected interactive Default desktop"
            ),
        ));
    }
    Ok(())
}

fn environment_error(operation: &str, reason: impl Into<String>) -> PlatformError {
    PlatformError::Failed {
        cause: controlfreak_core::FailureCause::ControlEnvironmentUnavailable,
        operation: operation.to_owned(),
        reason: format!(
            "state-changing input was refused because ControlFreak cannot verify a visible interactive desktop: {}",
            reason.into()
        ),
    }
}

fn environment_api_error(ApiError { api, reason }: ApiError) -> PlatformError {
    PlatformError::Failed {
        cause: controlfreak_core::FailureCause::ControlEnvironmentUnavailable,
        operation: api.to_owned(),
        reason: format!("could not validate the Windows input environment with {api}: {reason}"),
    }
}
