//! UI Automation: the controls of other programs, as assistive technology sees them.

use std::{ffi::c_void, rc::Rc};

use windows::{
    Win32::{
        Foundation::{HWND, RECT, VARIANT_FALSE},
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, SAFEARRAY},
            Ole::{
                SafeArrayAccessData, SafeArrayCreateVector, SafeArrayDestroy, SafeArrayUnaccessData,
            },
            Variant::{VARENUM, VARIANT, VT_ARRAY, VT_BOOL, VT_I4},
        },
        UI::Accessibility::{
            CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2,
            IUIAutomationCacheRequest, IUIAutomationCondition, IUIAutomationElement,
            IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
            IUIAutomationTogglePattern, IUIAutomationTreeWalker, TreeScope_Subtree,
            UIA_ExpandCollapsePatternId, UIA_InvokePatternId, UIA_PROPERTY_ID,
            UIA_RuntimeIdPropertyId, UIA_TogglePatternId,
        },
    },
    core::{Error, Interface},
};

use crate::{
    com::ComApartment,
    error::{CallError, Named},
};

/// Asks UI Automation, from one thread.
pub struct Automation {
    client: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    /// What is fetched with every element, in one trip to the other program.
    cache: IUIAutomationCacheRequest,
    /// Declared last, so it goes last.
    apartment: Rc<ComApartment>,
}

/// A control. What it says about itself is what it said when it was found.
pub struct Element {
    element: IUIAutomationElement,
    /// Declared last, so it goes last.
    apartment: Rc<ComApartment>,
}

/// What an element can do. It is fetched ahead, so using it is one call.
pub struct Pattern {
    action: Action,
    /// Declared last, so it goes last.
    _apartment: Rc<ComApartment>,
}

enum Action {
    Invoke(IUIAutomationInvokePattern),
    Toggle(IUIAutomationTogglePattern),
    ExpandCollapse(IUIAutomationExpandCollapsePattern),
}

/// Windows reports "there is none" as an error with a code that means success.
fn found<T>(result: windows::core::Result<T>) -> Result<Option<T>, Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.code().is_ok() => Ok(None),
        Err(error) => Err(error),
    }
}

impl Automation {
    /// `properties` are fetched with every element. The timeouts bound every question to another
    /// program.
    pub fn new(
        apartment: ComApartment,
        properties: impl IntoIterator<Item = UIA_PROPERTY_ID>,
        connection_timeout_ms: u32,
        transaction_timeout_ms: u32,
    ) -> Result<Self, CallError> {
        // SAFETY: COM is initialized on this thread, which `apartment` never leaves. The older
        // class exists on every supported Windows. Both go with the interface.
        let client: IUIAutomation = unsafe {
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
        }
        .named("CoCreateInstance(CUIAutomation)")?;
        if let Ok(bounded) = client.cast::<IUIAutomation2>() {
            // SAFETY: The interface is live. When it refuses, its own limits stay.
            unsafe {
                let _ = bounded.SetConnectionTimeout(connection_timeout_ms);
                let _ = bounded.SetTransactionTimeout(transaction_timeout_ms);
            }
        }
        // SAFETY: The interface is live.
        let walker = unsafe { client.ControlViewWalker() }.named("ControlViewWalker")?;
        // SAFETY: The interface is live.
        let cache = unsafe { client.CreateCacheRequest() }.named("CreateCacheRequest")?;
        for property in properties {
            // SAFETY: The interface is live.
            unsafe { cache.AddProperty(property) }.named("AddProperty")?;
        }
        Ok(Self {
            client,
            walker,
            cache,
            apartment: Rc::new(apartment),
        })
    }

    fn element(&self, element: IUIAutomationElement) -> Element {
        Element {
            element,
            apartment: Rc::clone(&self.apartment),
        }
    }

    /// The element of a window. A handle that names no window is an error.
    pub fn window(&self, hwnd: HWND) -> Result<Element, Error> {
        // SAFETY: The interfaces are live, and the window is looked up.
        unsafe { self.client.ElementFromHandleBuildCache(hwnd, &self.cache) }
            .map(|element| self.element(element))
    }

    /// The first element inside `within`, itself included, with this runtime ID.
    pub fn find_first(
        &self,
        within: &Element,
        runtime_id: &[i32],
    ) -> Result<Option<Element>, Error> {
        let condition = self.has_runtime_id(runtime_id)?;
        // SAFETY: The interfaces are live.
        let result = unsafe {
            within
                .element
                .FindFirstBuildCache(TreeScope_Subtree, &condition, &self.cache)
        };
        Ok(found(result)?.map(|element| self.element(element)))
    }

    /// Every element inside `within`, itself included, with this runtime ID.
    pub fn find_all(&self, within: &Element, runtime_id: &[i32]) -> Result<Vec<Element>, Error> {
        let condition = self.has_runtime_id(runtime_id)?;
        // SAFETY: The interfaces are live.
        let result = unsafe {
            within
                .element
                .FindAllBuildCache(TreeScope_Subtree, &condition, &self.cache)
        };
        let Some(list) = found(result)? else {
            return Ok(Vec::new());
        };
        // SAFETY: The list is live.
        (0..unsafe { list.Length() }?)
            // SAFETY: The list is live and checks the number.
            .map(|index| unsafe { list.GetElement(index) }.map(|element| self.element(element)))
            .collect()
    }

    pub fn first_child(&self, parent: &Element) -> Result<Option<Element>, Error> {
        // SAFETY: The interfaces are live.
        let result = unsafe {
            self.walker
                .GetFirstChildElementBuildCache(&parent.element, &self.cache)
        };
        Ok(found(result)?.map(|element| self.element(element)))
    }

    pub fn next_sibling(&self, element: &Element) -> Result<Option<Element>, Error> {
        // SAFETY: The interfaces are live.
        let result = unsafe {
            self.walker
                .GetNextSiblingElementBuildCache(&element.element, &self.cache)
        };
        Ok(found(result)?.map(|element| self.element(element)))
    }

    fn has_runtime_id(&self, runtime_id: &[i32]) -> Result<IUIAutomationCondition, Error> {
        let mut value = VARIANT::default();
        let array = NumberArray::new(runtime_id)?;
        // SAFETY: An empty VARIANT owns nothing, so writing its fields loses nothing. From here it
        // owns the array, whose kind it names, and clears it on drop; `into_raw` gave it up, so
        // nothing else does.
        unsafe {
            let fields = &mut *value.Anonymous.Anonymous;
            fields.vt = VARENUM(VT_ARRAY.0 | VT_I4.0);
            fields.Anonymous.parray = array.into_raw();
        }
        // SAFETY: The interface is live. It copies what it keeps of the value.
        unsafe {
            self.client
                .CreatePropertyCondition(UIA_RuntimeIdPropertyId, &value)
        }
    }
}

impl Element {
    /// What names the element for as long as it exists.
    pub fn runtime_id(&self) -> Result<Vec<i32>, Error> {
        // SAFETY: The element is live, and the array it returns is ours.
        let array = NumberArray(unsafe { self.element.GetRuntimeId() }?);
        array.numbers()
    }

    pub fn control_type(&self) -> Result<i32, Error> {
        // SAFETY: The element is live.
        unsafe { self.element.CachedControlType() }.map(|kind| kind.0)
    }

    pub fn process_id(&self) -> Result<i32, Error> {
        // SAFETY: The element is live.
        unsafe { self.element.CachedProcessId() }
    }

    pub fn name(&self) -> Result<String, Error> {
        // SAFETY: The element is live.
        unsafe { self.element.CachedName() }.map(|name| name.display().to_string())
    }

    /// Its place on the screen, empty when it has none.
    pub fn bounds(&self) -> RECT {
        // SAFETY: The element is live.
        unsafe { self.element.CachedBoundingRectangle() }.unwrap_or_default()
    }

    /// Whether a property is true. One that is not, was not fetched or is no yes or no is not.
    pub fn is(&self, property: UIA_PROPERTY_ID) -> bool {
        // SAFETY: The element is live.
        unsafe { self.element.GetCachedPropertyValue(property) }
            .is_ok_and(|value| truth(&value) == Some(true))
    }

    /// Whether a property is true, or `None` when the program does not answer it itself.
    pub fn says(&self, property: UIA_PROPERTY_ID) -> Result<Option<bool>, Error> {
        // SAFETY: The element is live. Asked to leave out defaults, it returns a value of another
        // kind for a property that has none.
        unsafe { self.element.GetCachedPropertyValueEx(property, true) }.map(|value| truth(&value))
    }

    fn pattern(&self, action: Action) -> Pattern {
        Pattern {
            action,
            _apartment: Rc::clone(&self.apartment),
        }
    }

    /// Does what a click would, through the older interface that every element has. A test asks for
    /// it where nothing may happen.
    #[cfg(any(test, feature = "testing"))]
    pub fn do_default_action(&self) -> Result<(), Error> {
        use windows::Win32::UI::Accessibility::{
            IUIAutomationLegacyIAccessiblePattern, UIA_LegacyIAccessiblePatternId,
        };
        // SAFETY: The element is live, and the interface is the one of the pattern.
        unsafe {
            self.element
                .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                    UIA_LegacyIAccessiblePatternId,
                )?
                .DoDefaultAction()
        }
    }

    /// An error when the element cannot be pressed.
    pub fn invoke_pattern(&self) -> Result<Pattern, Error> {
        // SAFETY: The element is live, and the interface is the one of the pattern.
        unsafe { self.element.GetCurrentPatternAs(UIA_InvokePatternId) }
            .map(|pattern| self.pattern(Action::Invoke(pattern)))
    }

    /// An error when the element cannot be toggled.
    pub fn toggle_pattern(&self) -> Result<Pattern, Error> {
        // SAFETY: The element is live, and the interface is the one of the pattern.
        unsafe { self.element.GetCurrentPatternAs(UIA_TogglePatternId) }
            .map(|pattern| self.pattern(Action::Toggle(pattern)))
    }

    /// An error when the element cannot be expanded and collapsed.
    pub fn expand_collapse_pattern(&self) -> Result<Pattern, Error> {
        // SAFETY: The element is live, and the interface is the one of the pattern.
        unsafe {
            self.element
                .GetCurrentPatternAs(UIA_ExpandCollapsePatternId)
        }
        .map(|pattern| self.pattern(Action::ExpandCollapse(pattern)))
    }
}

impl Pattern {
    /// Presses, toggles or, with `open`, expands the element, and without it collapses it. Even
    /// when this fails, the program may have done it.
    pub fn act(&self, open: bool) -> Result<(), Error> {
        // SAFETY: Each interface is live.
        unsafe {
            match &self.action {
                Action::Invoke(pattern) => pattern.Invoke(),
                Action::Toggle(pattern) => pattern.Toggle(),
                Action::ExpandCollapse(pattern) if open => pattern.Expand(),
                Action::ExpandCollapse(pattern) => pattern.Collapse(),
            }
        }
    }
}

/// The yes or no in a value, or `None` when it holds something else.
fn truth(value: &VARIANT) -> Option<bool> {
    // SAFETY: The kind says which member is meant; the second one is read only when it is that.
    unsafe {
        let fields = &value.Anonymous.Anonymous;
        (fields.vt == VT_BOOL).then(|| fields.Anonymous.boolVal != VARIANT_FALSE)
    }
}

/// A list of numbers as COM passes it, destroyed on drop. It is null for an empty one from Windows.
struct NumberArray(*mut SAFEARRAY);

impl NumberArray {
    fn new(numbers: &[i32]) -> Result<Self, Error> {
        let length = u32::try_from(numbers.len()).map_err(|_| Error::from_thread())?;
        // SAFETY: Makes a list of this many numbers of this kind.
        let array = Self(unsafe { SafeArrayCreateVector(VT_I4, 0, length) });
        if array.0.is_null() {
            return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
        }
        array.with_data(|data| {
            // SAFETY: The list has room for exactly this many numbers and is new, so the two do
            // not overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(numbers.as_ptr(), data.cast(), numbers.len());
            }
        })?;
        Ok(array)
    }

    /// Gives the list to whoever destroys it.
    fn into_raw(self) -> *mut SAFEARRAY {
        let array = self.0;
        std::mem::forget(self);
        array
    }

    fn with_data<T>(&self, read: impl FnOnce(*mut c_void) -> T) -> Result<T, Error> {
        let mut data = std::ptr::null_mut();
        // SAFETY: The list is live and `data` is a writable local. The lock is given back below.
        unsafe { SafeArrayAccessData(self.0, &raw mut data) }?;
        let value = read(data);
        // SAFETY: The list is live and was locked above.
        let _ = unsafe { SafeArrayUnaccessData(self.0) };
        Ok(value)
    }

    fn numbers(&self) -> Result<Vec<i32>, Error> {
        if self.0.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: The list is live.
        let header = unsafe { &*self.0 };
        if header.cDims != 1 || header.cbElements != 4 {
            return Err(Error::new(
                windows::Win32::Foundation::E_UNEXPECTED,
                "unexpected runtime ID shape",
            ));
        }
        let length = usize::try_from(header.rgsabound[0].cElements).unwrap_or(0);
        if length == 0 {
            return Ok(Vec::new());
        }
        self.with_data(|data| {
            // SAFETY: The list has one row of this many numbers, four bytes each, as checked. They
            // are copied while it is locked.
            unsafe { std::slice::from_raw_parts(data.cast::<i32>(), length) }.to_vec()
        })
    }
}

impl Drop for NumberArray {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: The list is ours and is destroyed once.
            let _ = unsafe { SafeArrayDestroy(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_come_back_from_a_list_as_they_went_in() {
        for numbers in [&[][..], &[42], &[1, -2, i32::MAX, i32::MIN]] {
            assert_eq!(
                NumberArray::new(numbers).unwrap().numbers().unwrap(),
                numbers
            );
        }
        let none = NumberArray(std::ptr::null_mut());
        assert!(none.numbers().unwrap().is_empty());
    }

    #[test]
    fn a_value_is_true_only_when_it_is_a_yes() {
        assert_eq!(truth(&VARIANT::from(true)), Some(true));
        assert_eq!(truth(&VARIANT::from(false)), Some(false));
        assert_eq!(truth(&VARIANT::from(1_i32)), None);
        assert_eq!(truth(&VARIANT::default()), None);
    }
}
