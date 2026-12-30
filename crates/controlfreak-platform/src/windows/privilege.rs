use controlfreak_core::{IntegrityLevel, PlatformError, RefusalCause, SecurityContext};
use windows::Win32::Foundation::{HWND, POINT};

use controlfreak_win32::{
    process::{Process, Token},
    window,
};

const UNTRUSTED_RID: u32 = 0x0000;
const LOW_RID: u32 = 0x1000;
const MEDIUM_RID: u32 = 0x2000;
const MEDIUM_PLUS_RID: u32 = 0x2100;
const HIGH_RID: u32 = 0x3000;
const SYSTEM_RID: u32 = 0x4000;
const PROTECTED_RID: u32 = 0x5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TokenIntegrity {
    level: IntegrityLevel,
    rid: u32,
}

pub(super) fn current_security_context() -> Result<SecurityContext, PlatformError> {
    let token = Token::current().map_err(|reason| PlatformError::Unavailable {
        reason: format!("could not inspect the ControlFreak process token: {reason}"),
    })?;
    let integrity = token_integrity(&token).map_err(|reason| PlatformError::Unavailable {
        reason: format!("could not determine the ControlFreak integrity level: {reason}"),
    })?;
    let elevated = token
        .is_elevated()
        .map_err(|reason| PlatformError::Unavailable {
            reason: format!("could not determine whether ControlFreak is elevated: {reason}"),
        })?;
    Ok(SecurityContext {
        elevated,
        windows_integrity_level: integrity.level,
    })
}

pub(super) fn ensure_window_integrity(operation: &str, hwnd: HWND) -> Result<(), PlatformError> {
    if hwnd.is_invalid() {
        return Err(PlatformError::TargetIntegrityUnavailable {
            operation: operation.to_owned(),
            reason: "Windows reported no target window".to_owned(),
        });
    }
    let (_, process_id) = window::thread_and_process(hwnd);
    if process_id == 0 {
        return Err(PlatformError::TargetIntegrityUnavailable {
            operation: operation.to_owned(),
            reason: "Windows reported no process for the target window".to_owned(),
        });
    }
    let target = process_integrity(process_id).map_err(|reason| {
        PlatformError::TargetIntegrityUnavailable {
            operation: operation.to_owned(),
            reason: format!("process {process_id}: {reason}"),
        }
    })?;
    let server = current_process_integrity().map_err(|reason| {
        PlatformError::TargetIntegrityUnavailable {
            operation: operation.to_owned(),
            reason: format!("could not revalidate the ControlFreak process integrity: {reason}"),
        }
    })?;
    validate_integrity_boundary(operation, process_id, server, target)
}

pub(super) fn ensure_point_integrity(operation: &str, point: POINT) -> Result<(), PlatformError> {
    let Some(target) = window::at_point(point) else {
        return Err(PlatformError::TargetIntegrityUnavailable {
            operation: operation.to_owned(),
            reason: format!(
                "Windows reported no input target at virtual-screen point ({}, {})",
                point.x, point.y
            ),
        });
    };
    ensure_window_integrity(operation, target)?;
    match window::root(target) {
        Some(root) if root != target => ensure_window_integrity(operation, root),
        _ => Ok(()),
    }
}

/// What the owned-window rule compares between the process of the session's approved window and
/// the process of a window it owns: the integrity level, and whether the process has UI Access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Standing {
    rid: u32,
    ui_access: bool,
}

/// The standing of process `process_id`, read from its token.
pub(super) fn process_standing(process_id: u32) -> Result<Standing, String> {
    let process = Process::open(process_id)
        .map_err(|error| format!("could not open process {process_id}: {error}"))?;
    let token = process.token()?;
    Ok(Standing {
        rid: token.integrity_rid()?,
        ui_access: token.has_ui_access()?,
    })
}

/// Whether a window of the `owned` process may take input that a session on a window of the
/// `approved` process addresses to it. The two must run at exactly the same integrity level, so
/// the window cannot reach anything that a session on the owner could not, and the owned process
/// must not have UI Access, which lets a process drive higher-integrity windows. A standing that
/// cannot be read refuses.
pub(super) fn ensure_same_standing(
    operation: &str,
    approved: Result<Standing, String>,
    owned: Result<Standing, String>,
) -> Result<(), PlatformError> {
    let unreadable = |reason: String| PlatformError::TargetIntegrityUnavailable {
        operation: operation.to_owned(),
        reason,
    };
    let approved = approved
        .map_err(|reason| unreadable(format!("the approved window's process: {reason}")))?;
    let owned =
        owned.map_err(|reason| unreadable(format!("the named window's process: {reason}")))?;
    if owned.rid != approved.rid {
        return Err(PlatformError::refused(
            RefusalCause::NotOwnedWindow,
            "the named window's process runs at another integrity level than the approved window's, so this session cannot send it input",
        ));
    }
    if owned.ui_access {
        return Err(PlatformError::refused(
            RefusalCause::NotOwnedWindow,
            "the named window's process has UI Access, so this session cannot send it input",
        ));
    }
    Ok(())
}

fn current_process_integrity() -> Result<TokenIntegrity, String> {
    token_integrity(&Token::current()?)
}

fn process_integrity(process_id: u32) -> Result<TokenIntegrity, String> {
    let process = Process::open(process_id)
        .map_err(|error| format!("could not open the process for an integrity query: {error}"))?;
    token_integrity(&process.token()?)
}

fn token_integrity(token: &Token) -> Result<TokenIntegrity, String> {
    let rid = token.integrity_rid()?;
    Ok(TokenIntegrity {
        level: integrity_level(rid),
        rid,
    })
}

const fn integrity_level(rid: u32) -> IntegrityLevel {
    match rid {
        UNTRUSTED_RID..LOW_RID => IntegrityLevel::Untrusted,
        LOW_RID..MEDIUM_RID => IntegrityLevel::Low,
        MEDIUM_RID..MEDIUM_PLUS_RID => IntegrityLevel::Medium,
        MEDIUM_PLUS_RID..HIGH_RID => IntegrityLevel::MediumPlus,
        HIGH_RID..SYSTEM_RID => IntegrityLevel::High,
        SYSTEM_RID..PROTECTED_RID => IntegrityLevel::System,
        PROTECTED_RID.. => IntegrityLevel::Protected,
    }
}

#[cfg(test)]
const fn token_integrity_from_level(level: IntegrityLevel) -> TokenIntegrity {
    let rid = match level {
        IntegrityLevel::Untrusted => UNTRUSTED_RID,
        IntegrityLevel::Low => LOW_RID,
        IntegrityLevel::Medium => MEDIUM_RID,
        IntegrityLevel::MediumPlus => MEDIUM_PLUS_RID,
        IntegrityLevel::High => HIGH_RID,
        IntegrityLevel::System => SYSTEM_RID,
        IntegrityLevel::Protected => PROTECTED_RID,
        IntegrityLevel::Unknown => 0,
    };
    TokenIntegrity { level, rid }
}

fn validate_integrity_boundary(
    operation: &str,
    process_id: u32,
    server: TokenIntegrity,
    target: TokenIntegrity,
) -> Result<(), PlatformError> {
    if server.level == IntegrityLevel::Unknown {
        return Err(PlatformError::TargetIntegrityUnavailable {
            operation: operation.to_owned(),
            reason: "the ControlFreak process integrity level is unknown".to_owned(),
        });
    }
    if target.rid > server.rid {
        return Err(PlatformError::HigherIntegrityTarget {
            operation: operation.to_owned(),
            process_id,
            server_integrity: server.level,
            target_integrity: target.level,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_windows_integrity_rids() {
        assert_eq!(integrity_level(LOW_RID), IntegrityLevel::Low);
        assert_eq!(integrity_level(MEDIUM_RID), IntegrityLevel::Medium);
        assert_eq!(integrity_level(MEDIUM_PLUS_RID), IntegrityLevel::MediumPlus);
        assert_eq!(integrity_level(HIGH_RID), IntegrityLevel::High);
        assert_eq!(integrity_level(SYSTEM_RID), IntegrityLevel::System);
    }

    #[test]
    fn mixed_integrity_policy_accepts_equal_or_lower_targets() {
        let medium = token_integrity_from_level(IntegrityLevel::Medium);
        let low = token_integrity_from_level(IntegrityLevel::Low);
        assert!(validate_integrity_boundary("test", 7, medium, medium).is_ok());
        assert!(validate_integrity_boundary("test", 7, medium, low).is_ok());
    }

    #[test]
    fn an_owned_window_needs_the_same_integrity_level_and_no_ui_access() {
        let standing = |level, ui_access| {
            Ok(Standing {
                rid: token_integrity_from_level(level).rid,
                ui_access,
            })
        };
        let medium = || standing(IntegrityLevel::Medium, false);
        assert!(ensure_same_standing("test", medium(), medium()).is_ok());
        // The owner's UI Access does not matter; only the window that receives input.
        assert!(
            ensure_same_standing("test", standing(IntegrityLevel::Medium, true), medium()).is_ok()
        );
        for owned in [
            standing(IntegrityLevel::High, false),
            standing(IntegrityLevel::Low, false),
            standing(IntegrityLevel::Medium, true),
        ] {
            let error = ensure_same_standing("test", medium(), owned).unwrap_err();
            assert_eq!(error.reason_code(), Some("not_owned_window"), "{error}");
            assert!(!error.retryable());
        }
        // A token that cannot be read refuses, on either side.
        for (owner, owned) in [
            (Err("denied".to_owned()), medium()),
            (medium(), Err("denied".to_owned())),
        ] {
            assert!(matches!(
                ensure_same_standing("test", owner, owned),
                Err(PlatformError::TargetIntegrityUnavailable { .. })
            ));
        }
    }

    #[test]
    fn mixed_integrity_policy_has_a_dedicated_higher_target_error() {
        let error = validate_integrity_boundary(
            "test",
            42,
            token_integrity_from_level(IntegrityLevel::Medium),
            token_integrity_from_level(IntegrityLevel::High),
        )
        .expect_err("higher-integrity target must be refused");
        assert!(matches!(
            error,
            PlatformError::HigherIntegrityTarget { process_id: 42, .. }
        ));
    }
}
