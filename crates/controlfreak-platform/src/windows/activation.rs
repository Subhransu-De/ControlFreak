use controlfreak_core::PlatformError;

pub(super) trait Activation {
    /// Validate identity, desktop and both target and foreground integrity on every poll.
    fn validate(&mut self) -> Result<bool, PlatformError>;
    fn activate(&mut self) -> Result<bool, PlatformError>;
    fn elapsed_ms(&self) -> u64;
    fn wait(&mut self, milliseconds: u64);
    /// Time Windows may take on top of the request's timeout, to switch desktops.
    fn allowance_ms(&self) -> u64 {
        0
    }
}

/// Poll every 10 ms; retry at 0, 50, 150, 350 ms, then every 200 ms.
/// Never retry after an accepted activation, or after validation fails.
pub(super) fn focus(
    driver: &mut impl Activation,
    timeout_ms: u32,
) -> Result<(u32, u64), PlatformError> {
    if !(100..=5_000).contains(&timeout_ms) {
        return Err(PlatformError::InvalidArgument {
            argument: "timeout_ms".into(),
            reason: "must be between 100 and 5000".into(),
        });
    }
    let timeout_ms = u64::from(timeout_ms) + driver.allowance_ms();
    let mut attempts = 0;
    let mut accepted = false;
    let mut next_attempt = 0;
    let mut backoff = 50;
    loop {
        if driver.validate()? {
            return Ok((attempts, driver.elapsed_ms()));
        }
        let elapsed_ms = driver.elapsed_ms();
        if elapsed_ms >= timeout_ms {
            return Err(PlatformError::ActivationFailed {
                reason: if accepted {
                    "settle_timeout"
                } else {
                    "activation_refused"
                }
                .into(),
                attempts,
                elapsed_ms,
            });
        }
        if !accepted && elapsed_ms >= next_attempt {
            attempts += 1;
            accepted = driver.activate()?;
            next_attempt = driver.elapsed_ms() + backoff;
            backoff = (backoff * 2).min(200);
        }
        driver.wait(10.min(timeout_ms.saturating_sub(driver.elapsed_ms())));
    }
}

/// What the live foreground says about an activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Standing {
    /// The target is in front and shown.
    Done,
    /// Windows has not finished.
    Pending,
    /// Another window that does not belong to the target's application took the foreground.
    Competing,
}

/// Judges one reading of the foreground. `cloaked` is whether the compositor still hides the
/// target, as it does until Windows has switched to its virtual desktop. Until then the target can
/// already be the foreground window without being on screen, and once Windows accepted the request
/// (`accepted`) the shell may put windows of its own in front on the way. Neither is an answer.
pub(super) fn standing(target_in_front: bool, cloaked: bool, accepted: bool) -> Standing {
    match (target_in_front, cloaked) {
        (true, false) => Standing::Done,
        (true, true) => Standing::Pending,
        (false, true) if accepted => Standing::Pending,
        (false, _) => Standing::Competing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hidden_target_is_never_done_and_tolerates_others_only_after_acceptance() {
        for (in_front, cloaked, accepted, expected) in [
            (true, false, false, Standing::Done),
            (true, false, true, Standing::Done),
            (true, true, false, Standing::Pending),
            (true, true, true, Standing::Pending),
            (false, true, true, Standing::Pending),
            // Nothing was asked of Windows yet, or it refused: another window is the user's.
            (false, true, false, Standing::Competing),
            // On a shown target the rule is the same whether or not Windows accepted.
            (false, false, false, Standing::Competing),
            (false, false, true, Standing::Competing),
        ] {
            assert_eq!(
                standing(in_front, cloaked, accepted),
                expected,
                "in_front={in_front} cloaked={cloaked} accepted={accepted}"
            );
        }
    }

    struct Fake {
        time: u64,
        calls: Vec<u64>,
        accept_at: u64,
        foreground_at: u64,
        invalid_at: u64,
        allowance: u64,
    }
    impl Activation for Fake {
        fn validate(&mut self) -> Result<bool, PlatformError> {
            if self.time >= self.invalid_at {
                return Err(PlatformError::TargetInvalidated {
                    reason: "synthetic focus theft".into(),
                });
            }
            Ok(self.time >= self.foreground_at)
        }
        fn activate(&mut self) -> Result<bool, PlatformError> {
            self.calls.push(self.time);
            Ok(self.time >= self.accept_at)
        }
        fn elapsed_ms(&self) -> u64 {
            self.time
        }
        fn wait(&mut self, milliseconds: u64) {
            self.time += milliseconds;
        }
        fn allowance_ms(&self) -> u64 {
            self.allowance
        }
    }
    fn fixture() -> Fake {
        Fake {
            time: 0,
            calls: vec![],
            accept_at: 150,
            foreground_at: 700,
            invalid_at: u64::MAX,
            allowance: 0,
        }
    }
    #[test]
    fn a_desktop_switch_gets_its_allowance_on_top_of_the_timeout() {
        let mut driver = fixture();
        assert!(focus(&mut driver, 500).is_err());
        let mut driver = fixture();
        driver.allowance = 300;
        assert_eq!(focus(&mut driver, 500).unwrap(), (3, 700));
        let mut driver = fixture();
        driver.allowance = 300;
        driver.foreground_at = u64::MAX;
        assert!(matches!(
            focus(&mut driver, 500),
            Err(PlatformError::ActivationFailed {
                elapsed_ms: 800,
                ..
            })
        ));
    }
    #[test]
    fn retries_refusal_then_waits_for_slow_activation() {
        let mut driver = fixture();
        assert_eq!(focus(&mut driver, 1_000).unwrap(), (3, 700));
        assert_eq!(driver.calls, [0, 50, 150]);
    }
    #[test]
    fn bounded_refusal_and_settle_timeout_are_distinct() {
        for accepted in [false, true] {
            let mut driver = fixture();
            driver.accept_at = if accepted { 0 } else { u64::MAX };
            driver.foreground_at = u64::MAX;
            let error = focus(&mut driver, 500).unwrap_err();
            assert!(
                matches!(error, PlatformError::ActivationFailed { reason, elapsed_ms: 500, .. }
                if reason == if accepted { "settle_timeout" } else { "activation_refused" })
            );
            assert_eq!(driver.calls.len(), if accepted { 1 } else { 4 });
        }
    }
    #[test]
    fn invalidation_stops_before_another_activation() {
        for invalid_at in [0, 40, 100, 400] {
            let mut driver = fixture();
            driver.invalid_at = invalid_at;
            assert!(matches!(
                focus(&mut driver, 1_000),
                Err(PlatformError::TargetInvalidated { .. })
            ));
            assert!(driver.calls.iter().all(|time| *time < invalid_at));
        }
    }
    #[test]
    fn validates_budget_before_any_attempt() {
        for timeout in [0, 99, 5_001, u32::MAX] {
            let mut driver = fixture();
            assert!(focus(&mut driver, timeout).is_err());
            assert!(driver.calls.is_empty());
        }
    }
}
