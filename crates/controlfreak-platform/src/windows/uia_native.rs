//! The UI Automation client behind `uia::Tree`. It lives on the helper's walker thread, which
//! joined the multithreaded apartment, and is never shared with another thread.

use super::desktop::initialize_com;
use super::uia::{ActError, NodeFacts, Tree, TreeError};
use controlfreak_core::ElementAction;
use controlfreak_win32::{
    uia::{Automation, Element},
    window,
};
use windows::Win32::{
    Foundation::{HWND, RECT},
    UI::Accessibility::{
        UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId, UIA_E_ELEMENTNOTAVAILABLE,
        UIA_EditControlTypeId, UIA_HasKeyboardFocusPropertyId,
        UIA_IsDockPatternAvailablePropertyId, UIA_IsEnabledPropertyId,
        UIA_IsExpandCollapsePatternAvailablePropertyId, UIA_IsGridItemPatternAvailablePropertyId,
        UIA_IsGridPatternAvailablePropertyId, UIA_IsInvokePatternAvailablePropertyId,
        UIA_IsItemContainerPatternAvailablePropertyId, UIA_IsKeyboardFocusablePropertyId,
        UIA_IsMultipleViewPatternAvailablePropertyId, UIA_IsOffscreenPropertyId,
        UIA_IsPasswordPropertyId, UIA_IsRangeValuePatternAvailablePropertyId,
        UIA_IsScrollItemPatternAvailablePropertyId, UIA_IsScrollPatternAvailablePropertyId,
        UIA_IsSelectionItemPatternAvailablePropertyId, UIA_IsSelectionPatternAvailablePropertyId,
        UIA_IsTableItemPatternAvailablePropertyId, UIA_IsTablePatternAvailablePropertyId,
        UIA_IsTextPatternAvailablePropertyId, UIA_IsTogglePatternAvailablePropertyId,
        UIA_IsTransformPatternAvailablePropertyId, UIA_IsValuePatternAvailablePropertyId,
        UIA_IsVirtualizedItemPatternAvailablePropertyId, UIA_IsWindowPatternAvailablePropertyId,
        UIA_NamePropertyId, UIA_PROPERTY_ID, UIA_ProcessIdPropertyId, UIA_RuntimeIdPropertyId,
    },
};

/// Bounds one cross-process call inside UI Automation itself, below the helper's watchdog.
const CONNECTION_TIMEOUT_MS: u32 = 1_000;
const TRANSACTION_TIMEOUT_MS: u32 = 2_000;

/// Availability properties in the order of `ElementPattern::ALL`; the index is the pattern bit.
const PATTERN_PROPERTIES: [UIA_PROPERTY_ID; 20] = [
    UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsTogglePatternAvailablePropertyId,
    UIA_IsValuePatternAvailablePropertyId,
    UIA_IsRangeValuePatternAvailablePropertyId,
    UIA_IsSelectionPatternAvailablePropertyId,
    UIA_IsSelectionItemPatternAvailablePropertyId,
    UIA_IsExpandCollapsePatternAvailablePropertyId,
    UIA_IsScrollPatternAvailablePropertyId,
    UIA_IsScrollItemPatternAvailablePropertyId,
    UIA_IsGridPatternAvailablePropertyId,
    UIA_IsGridItemPatternAvailablePropertyId,
    UIA_IsTablePatternAvailablePropertyId,
    UIA_IsTableItemPatternAvailablePropertyId,
    UIA_IsTextPatternAvailablePropertyId,
    UIA_IsWindowPatternAvailablePropertyId,
    UIA_IsTransformPatternAvailablePropertyId,
    UIA_IsDockPatternAvailablePropertyId,
    UIA_IsMultipleViewPatternAvailablePropertyId,
    UIA_IsVirtualizedItemPatternAvailablePropertyId,
    UIA_IsItemContainerPatternAvailablePropertyId,
];

/// Properties fetched with every element in one cross-process round trip. No value property
/// is requested, so no control's text value ever reaches this process.
const FACT_PROPERTIES: [UIA_PROPERTY_ID; 10] = [
    UIA_RuntimeIdPropertyId,
    UIA_ControlTypePropertyId,
    UIA_NamePropertyId,
    UIA_IsEnabledPropertyId,
    UIA_IsKeyboardFocusablePropertyId,
    UIA_HasKeyboardFocusPropertyId,
    UIA_IsOffscreenPropertyId,
    UIA_IsPasswordPropertyId,
    UIA_ProcessIdPropertyId,
    UIA_BoundingRectanglePropertyId,
];

pub(super) struct UiaClient(Automation);

impl UiaClient {
    /// Creates the client on the calling thread, which must be the walker thread for its life.
    pub(super) fn open() -> Result<Self, String> {
        let apartment = initialize_com().map_err(|error| error.to_string())?;
        Automation::new(
            apartment,
            FACT_PROPERTIES.into_iter().chain(PATTERN_PROPERTIES),
            CONNECTION_TIMEOUT_MS,
            TRANSACTION_TIMEOUT_MS,
        )
        .map(Self)
        .map_err(|error| format!("{}: {}", error.call, error.reason))
    }

    /// The element of a window. UI Automation reports a stale handle as an error.
    fn window(&self, hwnd: usize) -> Result<Element, TreeError> {
        self.0
            .window(HWND(hwnd as *mut core::ffi::c_void))
            .map_err(|error| tree_error(&error))
    }
}

impl Tree for UiaClient {
    type Node = Element;

    fn root(
        &self,
        hwnd: usize,
        within: Option<&[i32]>,
    ) -> Result<(Self::Node, NodeFacts), TreeError> {
        let window = self.window(hwnd)?;
        let element = match within {
            None => window,
            Some(runtime_id) => self
                .0
                .find_first(&window, runtime_id)
                .map_err(|error| tree_error(&error))?
                .ok_or_else(|| TreeError::Gone("element not found".to_owned()))?,
        };
        let facts = facts(&element)?;
        Ok((element, facts))
    }

    fn first_child(&self, node: &Self::Node) -> Result<Option<(Self::Node, NodeFacts)>, TreeError> {
        with_facts(self.0.first_child(node))
    }

    fn next_sibling(
        &self,
        node: &Self::Node,
    ) -> Result<Option<(Self::Node, NodeFacts)>, TreeError> {
        with_facts(self.0.next_sibling(node))
    }

    fn find_all(
        &self,
        hwnd: usize,
        runtime_id: &[i32],
    ) -> Result<Vec<(Self::Node, NodeFacts)>, TreeError> {
        let window = self.window(hwnd)?;
        self.0
            .find_all(&window, runtime_id)
            .map_err(|error| TreeError::Failed(error.to_string()))?
            .into_iter()
            .map(|element| {
                let facts = facts(&element)?;
                Ok((element, facts))
            })
            .collect()
    }

    fn act(
        &self,
        node: &Self::Node,
        action: ElementAction,
        ready: &dyn Fn() -> Result<(), controlfreak_core::PlatformError>,
    ) -> Result<(), ActError> {
        // Obtained before the last check, so that a provider that is slow to hand it out cannot
        // delay the call past that check.
        let pattern = match action {
            ElementAction::Invoke => node.invoke_pattern(),
            ElementAction::Toggle => node.toggle_pattern(),
            ElementAction::Expand | ElementAction::Collapse => node.expand_collapse_pattern(),
        }
        .map_err(|error| ActError::Refused(error.to_string()))?;
        ready().map_err(ActError::NotReady)?;
        // Whatever the call returned, the provider may have changed the element before it
        // failed, so the effect of a failed call is unknown.
        pattern
            .act(action != ElementAction::Collapse)
            .map_err(|error| ActError::Unknown(error.to_string()))
    }

    fn in_front(&self, hwnd: usize, pid: u32) -> Result<(), controlfreak_core::PlatformError> {
        super::environment::ensure_interactive_input_desktop("act_on_element")?;
        let target = HWND(hwnd as *mut core::ffi::c_void);
        // A stale handle reads as no owner and not minimized.
        let (_, owner) = window::thread_and_process(target);
        if window::foreground() != target || window::is_minimized(target) || owner != pid {
            return Err(controlfreak_core::PlatformError::refused(
                controlfreak_core::RefusalCause::NotForeground,
                "the approved window is no longer in front and not minimized, so nothing was done; call focus_window on it",
            ));
        }
        Ok(())
    }
}

/// Pairs a neighbour the walker returned with its facts; a null element means none.
fn with_facts(
    element: windows::core::Result<Option<Element>>,
) -> Result<Option<(Element, NodeFacts)>, TreeError> {
    let Some(element) = element.map_err(|error| tree_error(&error))? else {
        return Ok(None);
    };
    let facts = facts(&element)?;
    Ok(Some((element, facts)))
}

fn tree_error(error: &windows::core::Error) -> TreeError {
    #[allow(clippy::cast_possible_wrap)]
    let gone = error.code().0 == UIA_E_ELEMENTNOTAVAILABLE as i32;
    if gone {
        TreeError::Gone(error.to_string())
    } else {
        TreeError::Failed(error.to_string())
    }
}

/// Whether the element is a password field. A failed read counts as yes. A provider that does not
/// answer the property itself gets UI Automation's default `false`, so that default is ignored
/// and an edit control without its own answer counts as one too: a name is withheld rather than
/// exposed.
fn is_password(element: &Element, control_type: i32) -> bool {
    match element.says(UIA_IsPasswordPropertyId) {
        Ok(Some(password)) => password,
        Ok(None) => control_type == UIA_EditControlTypeId.0,
        Err(_) => true,
    }
}

fn facts(element: &Element) -> Result<NodeFacts, TreeError> {
    let failed = |error: windows::core::Error| tree_error(&error);
    let runtime_id = element.runtime_id().map_err(failed)?;
    let control_type = element.control_type().map_err(failed)?;
    let process_id = element.process_id().map_err(failed)?;
    let name = element.name().map_err(failed)?;
    let mut patterns = 0_u32;
    for (bit, property) in PATTERN_PROPERTIES.iter().enumerate() {
        if element.is(*property) {
            patterns |= 1 << bit;
        }
    }
    Ok(NodeFacts {
        runtime_id,
        control_type,
        name,
        enabled: element.is(UIA_IsEnabledPropertyId),
        focusable: element.is(UIA_IsKeyboardFocusablePropertyId),
        focused: element.is(UIA_HasKeyboardFocusPropertyId),
        offscreen: element.is(UIA_IsOffscreenPropertyId),
        password: is_password(element, control_type),
        process_id: u32::try_from(process_id).unwrap_or(0),
        rect: rect_of(element.bounds()),
        patterns,
    })
}

fn rect_of(rect: RECT) -> Option<[i32; 4]> {
    let width = rect.right.checked_sub(rect.left)?;
    let height = rect.bottom.checked_sub(rect.top)?;
    (width > 0 && height > 0).then_some([rect.left, rect.top, width, height])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::uia::{
        ActQuery, ActionEnvironment, ActionHelper, HelperEnvironment, QueryEnvironment, Snapshot,
        WalkQuery, perform, walk,
    };
    use crate::windows::uia_process::HelperPool;
    use controlfreak_core::{ElementPattern, ElementQueryLimit, ElementRole, MutationControl};
    use controlfreak_win32::{
        messages::answer_waiting,
        own_window::{OwnWindow, Procedure, WindowClass, WindowSpec},
    };
    use std::sync::atomic::AtomicBool;
    use std::{
        sync::{Mutex, mpsc},
        thread,
        time::{Duration, Instant},
    };
    use windows::Win32::{
        Foundation::{LPARAM, LRESULT, WPARAM},
        UI::WindowsAndMessaging::{
            BS_PUSHBUTTON, WINDOW_STYLE, WM_COMMAND, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        },
    };

    /// Button notifications (`WM_COMMAND`) the fixture windows received.
    static COMMANDS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    struct CountsCommands;

    impl Procedure for CountsCommands {
        fn answer(_: HWND, message: u32, _: WPARAM, _: LPARAM) -> Option<LRESULT> {
            if message == WM_COMMAND {
                COMMANDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            None
        }
    }

    /// A window this test process owns, with one real push button. It is visible, so UI
    /// Automation lists its child, but far off every display, out of the taskbar and never
    /// activated. Its thread pumps messages until the fixture closes, which destroys the window.
    struct Fixture {
        window: HWND,
        stop: Option<mpsc::Sender<()>>,
        owner: Option<thread::JoinHandle<()>>,
    }

    impl Fixture {
        fn open() -> Self {
            let (window_sender, window_receiver) = mpsc::channel();
            let (stop, stop_receiver) = mpsc::channel::<()>();
            let owner = thread::spawn(move || {
                static CLASS: std::sync::OnceLock<WindowClass<CountsCommands>> =
                    std::sync::OnceLock::new();
                let class = CLASS.get_or_init(|| {
                    WindowClass::register("ControlFreakUiaFixture").expect("fixture class")
                });
                let window = OwnWindow::new(
                    class,
                    &WindowSpec {
                        title: "ControlFreak UIA fixture",
                        style: WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                        extended: WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                        left: -20_000,
                        top: -20_000,
                        width: 300,
                        height: 200,
                        ..Default::default()
                    },
                )
                .expect("fixture window");
                // The window takes its button with it.
                let _button = OwnWindow::button(&WindowSpec {
                    title: "Ping",
                    style: WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON.cast_unsigned()),
                    left: 10,
                    top: 10,
                    width: 80,
                    height: 30,
                    owner: Some(window.handle()),
                    ..Default::default()
                })
                .expect("fixture button");
                // Only the handle's number crosses to the other thread.
                window_sender.send(window.handle().0 as usize).unwrap();
                while matches!(stop_receiver.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                    answer_waiting();
                    thread::sleep(Duration::from_millis(1));
                }
            });
            let window = HWND(window_receiver.recv().unwrap() as *mut core::ffi::c_void);
            Self {
                window,
                stop: Some(stop),
                owner: Some(owner),
            }
        }

        fn query(&self) -> WalkQuery {
            WalkQuery {
                hwnd: self.window.0 as usize,
                pid: std::process::id(),
                allowed_pids: vec![std::process::id()],
                within: None,
                name: Some("ping".into()),
                role: Some(ElementRole::Button),
                max_depth: 8,
                first_match: false,
                max_elements: 10,
                timeout_ms: 5_000,
            }
        }

        fn close(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(owner) = self.owner.take() {
                owner.join().unwrap();
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.close();
        }
    }

    fn assert_one_ping_button(snapshot: &Snapshot) {
        assert!(snapshot.root_answered);
        assert!(
            !snapshot
                .limits_reached
                .contains(&ElementQueryLimit::Timeout)
        );
        assert_eq!(snapshot.elements.len(), 1, "{snapshot:?}");
        let button = &snapshot.elements[0];
        assert_eq!(button.name, "Ping");
        assert!(button.patterns.contains(&ElementPattern::Invoke));
        assert!(!button.runtime_id.is_empty());
    }

    // An offscreen fixture must fail the first applicable gate. An unavailable input
    // desktop prevents even the foreground check, both locally and in the helper process.
    fn expected_refusal() -> &'static str {
        if super::super::environment::ensure_interactive_input_desktop("act_on_element").is_ok() {
            "not_foreground"
        } else {
            "control_environment_unavailable"
        }
    }

    /// Reads the fixture through the real UI Automation client in this process. Nothing outside
    /// this process is read.
    #[test]
    fn the_native_client_reads_a_real_button_by_role_and_name() {
        let mut fixture = Fixture::open();
        let client = UiaClient::open().expect("UI Automation client");
        let query = fixture.query();
        let out = Mutex::new(Snapshot::default());
        walk(
            &client,
            &query,
            Instant::now() + Duration::from_secs(5),
            &out,
        )
        .unwrap();
        let snapshot = out.into_inner().unwrap();
        assert_one_ping_button(&snapshot);

        // The runtime ID finds the same button again as the root of a scoped walk.
        let (_, found) = client
            .root(query.hwnd, Some(&snapshot.elements[0].runtime_id))
            .expect("the button by runtime ID");
        assert_eq!(found.name, "Ping");

        // An action finds it the same way, once. The window is this test's own, off every
        // display and never activated, so the real last check refuses it before the call.
        let pressed = COMMANDS.load(std::sync::atomic::Ordering::SeqCst);
        let action = ActQuery {
            hwnd: query.hwnd,
            pid: query.pid,
            runtime_id: snapshot.elements[0].runtime_id.clone(),
            action: ElementAction::Invoke,
            timeout_ms: 5_000,
        };
        let dispatched = AtomicBool::new(false);
        let refused = perform(&client, &action, &AtomicBool::new(false), &dispatched).unwrap_err();
        assert_eq!(refused.reason_code(), Some(expected_refusal()));
        assert!(!dispatched.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(COMMANDS.load(std::sync::atomic::Ordering::SeqCst), pressed);

        // With only that check passed over, the real pattern call presses the button. Nothing
        // here makes the window the foreground window.
        let in_front_for_test = InFront(&client);
        perform(
            &in_front_for_test,
            &action,
            &AtomicBool::new(false),
            &dispatched,
        )
        .expect("invoke");
        assert!(dispatched.load(std::sync::atomic::Ordering::SeqCst));
        let deadline = Instant::now() + Duration::from_secs(2);
        while COMMANDS.load(std::sync::atomic::Ordering::SeqCst) == pressed {
            assert!(
                Instant::now() < deadline,
                "the button never reported a press"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // The button has no toggle pattern, so nothing is sent for a toggle.
        let toggle = ActQuery {
            action: ElementAction::Toggle,
            ..action
        };
        let dispatched = AtomicBool::new(false);
        assert!(
            perform(
                &in_front_for_test,
                &toggle,
                &AtomicBool::new(false),
                &dispatched
            )
            .is_err()
        );
        assert!(!dispatched.load(std::sync::atomic::Ordering::SeqCst));

        fixture.close();
        // A closed window has no tree to read.
        assert!(client.root(query.hwnd, None).is_err());
    }

    /// The real client with its foreground check passed over, so a test can reach the real
    /// pattern call on a window that is never activated.
    struct InFront<'a>(&'a UiaClient);

    impl Tree for InFront<'_> {
        type Node = Element;
        fn root(
            &self,
            hwnd: usize,
            within: Option<&[i32]>,
        ) -> Result<(Self::Node, NodeFacts), TreeError> {
            self.0.root(hwnd, within)
        }
        fn first_child(
            &self,
            node: &Self::Node,
        ) -> Result<Option<(Self::Node, NodeFacts)>, TreeError> {
            self.0.first_child(node)
        }
        fn next_sibling(
            &self,
            node: &Self::Node,
        ) -> Result<Option<(Self::Node, NodeFacts)>, TreeError> {
            self.0.next_sibling(node)
        }
        fn find_all(
            &self,
            hwnd: usize,
            runtime_id: &[i32],
        ) -> Result<Vec<(Self::Node, NodeFacts)>, TreeError> {
            self.0.find_all(hwnd, runtime_id)
        }
        fn act(
            &self,
            node: &Self::Node,
            action: ElementAction,
            ready: &dyn Fn() -> Result<(), controlfreak_core::PlatformError>,
        ) -> Result<(), ActError> {
            self.0.act(node, action, ready)
        }
        fn in_front(&self, _: usize, _: u32) -> Result<(), controlfreak_core::PlatformError> {
            Ok(())
        }
    }

    /// Serves real UI Automation queries; started only as a child of the helper test below.
    #[test]
    #[ignore = "spawned only by the helper process test"]
    fn uia_uia_process() {
        crate::windows::uia::serve_uia_helper(std::io::stdin(), std::io::stdout().lock()).unwrap();
    }

    /// The real helper process, started from this test binary, reads a window of this process
    /// through the same pool, IPC and deadlines the server uses, and stays warm between queries.
    #[test]
    fn the_uia_process_reads_a_window_through_ipc() {
        let fixture = Fixture::open();
        let command = crate::OcrHelperCommand::new(std::env::current_exe().unwrap())
            .arg("--ignored")
            .arg("--exact")
            .arg("windows::uia_native::tests::uia_uia_process")
            .arg("--nocapture")
            .arg("--quiet");
        let pool = HelperPool::default();
        let answers = Mutex::new(Vec::new());
        let record = |outcome: Result<(), String>| answers.lock().unwrap().push(outcome);
        let environment = HelperEnvironment {
            command: &command,
            pool: &pool,
            answered: &record,
        };
        let control = MutationControl::default();
        let mut runtime_id = Vec::new();
        for _ in 0..2 {
            let snapshot = environment.walk(&fixture.query(), &control).unwrap();
            assert_one_ping_button(&snapshot);
            runtime_id.clone_from(&snapshot.elements[0].runtime_id);
        }
        assert_eq!(*answers.lock().unwrap(), [Ok(()), Ok(())]);
        assert!(pool.idle.lock().unwrap().is_some(), "the helper stays warm");

        // The same warm helper finds the button for an action request, then checks the window
        // itself right before the call. The fixture is never in front, so the helper answers
        // that it did not act, and stays warm.
        let actions = ActionHelper {
            helper: environment,
        };
        let sent = std::cell::Cell::new(0);
        let query = ActQuery {
            hwnd: fixture.window.0 as usize,
            pid: std::process::id(),
            runtime_id,
            action: ElementAction::Invoke,
            timeout_ms: 5_000,
        };
        let failure = actions
            .act(&query, &control, &|| sent.set(sent.get() + 1))
            .expect_err("the fixture is not in front");
        assert_eq!(sent.get(), 1);
        assert_eq!(failure.error.reason_code(), Some(expected_refusal()));
        assert!(!failure.dispatched, "{failure:?}");
        assert!(pool.idle.lock().unwrap().is_some(), "the helper stays warm");
    }
}
