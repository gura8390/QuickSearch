//! Real semantic actions for the native result header. Standard oleacc supplies
//! geometry, roles, focus and values; our COM children post checked logical sort
//! commands. No coordinates, synthetic clicks, notification pointers or UIPI changes.
//!
//! Threading: windows-implement 0.60.2 defaults Agile=true; this implementation
//! explicitly opts OUT, so neither IAgileObject nor the automatic FTM is exposed.
//! COM standard STA marshaling must deliver method calls on the creating UI
//! thread, checked before resolving base or accessing HWND state. Arc/atomics
//! protect lifetime data, and stored COM references are AgileReference wrappers
//! (not raw apartment-bound interfaces), including child->parent references.
//! Thus a final Release cannot race Rc/Cell or directly drop a stored STA proxy.
//! InstalledHeader itself is window-owned and destroyed only on WM_NCDESTROY on
//! that UI thread. CreatorThread/CallbackThread properties permit actual AA
//! diagnostics to verify the callback apartment; no successful Invoke is taken
//! as proof that sorting or focus really changed.
#![allow(non_snake_case)]

use anyhow::{Context, Result, ensure};
use std::{
    marker::PhantomData,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::*,
        System::{
            Com::{
                COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize, DISPATCH_FLAGS,
                DISPPARAMS, EXCEPINFO, IDispatch, IDispatch_Impl, IServiceProvider,
                IServiceProvider_Impl, ITypeInfo, SAFEARRAY,
            },
            Ole::{
                DispInvoke, IOleWindow, IOleWindow_Impl, SafeArrayAccessData,
                SafeArrayCreateVector, SafeArrayDestroy, SafeArrayUnaccessData,
            },
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
            Variant::{VARIANT, VT_I4},
        },
        UI::{
            Accessibility::*,
            Controls::{HDM_GETFOCUSEDITEM, HDM_SETFOCUSEDITEM},
            Input::KeyboardAndMouse::{GetFocus, SetFocus},
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::{
        AgileReference, BSTR, Error, GUID, IUnknown, IUnknownImpl, Interface, OutRef, PCWSTR, Ref,
        implement, w,
    },
};

const SUBCLASS_ID: usize = 0x5748_4143;
const INSTANCE: PCWSTR = w!("QuickSearch.HeaderAccessibility.Instance");
const CREATOR_THREAD: PCWSTR = w!("QuickSearch.HeaderAccessibility.CreatorThread");
const CALLBACK_THREAD: PCWSTR = w!("QuickSearch.HeaderAccessibility.CallbackThread");
const SORT_COLUMN: PCWSTR = w!("QuickSearch.HeaderAccessibility.SortColumn");
const PRIORITY_SORT: usize = 5;
const PRIORITY_DESCRIPTION: &str = "当前先按优先级分组，同组按自然名称排序";
const COLUMN_NAMES: [&str; 4] = ["名称", "所在目录", "大小", "修改时间"];
const APPLICATION_COLUMN_NAMES: [&str; 2] = ["启动入口", "类型"];

pub(crate) fn column_labels(applications: bool) -> [&'static str; 2] {
    if applications {
        APPLICATION_COLUMN_NAMES
    } else {
        [COLUMN_NAMES[1], COLUMN_NAMES[2]]
    }
}

fn known_column(name: &str) -> Option<(usize, &'static str)> {
    COLUMN_NAMES
        .into_iter()
        .enumerate()
        .find(|&(_, label)| name.starts_with(label))
        .or_else(|| {
            APPLICATION_COLUMN_NAMES
                .into_iter()
                .enumerate()
                .find(|&(_, label)| name.starts_with(label))
                .map(|(column, label)| (column + 1, label))
        })
        .or_else(|| name.starts_with("路径").then_some((1, COLUMN_NAMES[1])))
}

/// Keep on the UI thread until all windows and their subclasses are destroyed.
pub struct AccessibilityApartment {
    _same_thread: PhantomData<Rc<()>>,
}

impl AccessibilityApartment {
    pub fn initialize() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() }
            .context("无法初始化列标题无障碍COM线程")?;
        Ok(Self {
            _same_thread: PhantomData,
        })
    }
}

impl Drop for AccessibilityApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

struct Lifetime {
    header: usize,
    owner: usize,
    thread: u32,
    sort_message: u32,
    token: AtomicUsize,
    alive: AtomicBool,
}

impl Lifetime {
    fn header(&self) -> HWND {
        HWND(self.header as *mut _)
    }
    fn owner(&self) -> HWND {
        HWND(self.owner as *mut _)
    }
    fn check(&self) -> windows::core::Result<()> {
        if unsafe { GetCurrentThreadId() } != self.thread {
            return Err(Error::new(
                RPC_E_WRONG_THREAD,
                "列标题无障碍只能在所属UI线程调用",
            ));
        }
        let valid = self.alive.load(Ordering::Acquire)
            && unsafe {
                IsWindow(Some(self.header())).as_bool()
                    && IsWindow(Some(self.owner())).as_bool()
                    && GetPropW(self.header(), INSTANCE).0 as usize
                        == self.token.load(Ordering::Acquire)
            };
        if valid {
            unsafe {
                let _ = SetPropW(
                    self.header(),
                    CALLBACK_THREAD,
                    Some(HANDLE(self.thread as usize as *mut _)),
                );
            }
            Ok(())
        } else {
            Err(Error::new(CO_E_OBJNOTCONNECTED, "列标题窗口已关闭"))
        }
    }
}

#[implement(
    IAccessible,
    IOleWindow,
    IAccessibleEx,
    IServiceProvider,
    IRawElementProviderSimple,
    IInvokeProvider,
    Agile = false
)]
struct HeaderAccessible {
    base: AgileReference<IAccessible>,
    life: Arc<Lifetime>,
    /// Zero is the header root; 1..=4 is a child from the standard header.
    child: i32,
    parent: Option<AgileReference<IAccessible>>,
}

impl HeaderAccessible {
    fn base(&self) -> windows::core::Result<IAccessible> {
        self.life.check()?;
        self.base.resolve()
    }
    fn effective_child(&self, child: &VARIANT) -> windows::core::Result<VARIANT> {
        self.life.check()?;
        if child.vt() != VT_I4 {
            return Err(Error::new(E_INVALIDARG, "列标题子项必须是整数标识"));
        }
        let id = i32::try_from(child)?;
        if self.child == 0 && (0..=4).contains(&id) {
            Ok(VARIANT::from(id))
        } else if self.child > 0 && id == 0 {
            Ok(VARIANT::from(self.child))
        } else {
            Err(Error::new(E_INVALIDARG, "列标题子项超出范围"))
        }
    }

    fn column(&self, child: &VARIANT) -> windows::core::Result<(usize, &'static str)> {
        let effective = self.effective_child(child)?;
        let id = i32::try_from(&effective)?;
        if !(1..=4).contains(&id) {
            return Err(Error::new(E_INVALIDARG, "请选择实际的列标题"));
        }
        let name = unsafe { self.base()?.get_accName(&effective)? }.to_string();
        // Names come from the actual header, so visual column reordering does
        // not accidentally change the logical sort command.
        known_column(&name).ok_or_else(|| Error::new(E_INVALIDARG, "无法识别实际列标题名称"))
    }

    fn logical(&self, child: &VARIANT) -> windows::core::Result<usize> {
        self.column(child).map(|(logical, _)| logical)
    }

    fn selected_name(&self, base: &IAccessible) -> &'static str {
        let logical = self.selected_column().unwrap_or(0);
        if matches!(logical, 1 | 2) {
            return (1..=4)
                .find_map(|child| {
                    let name = unsafe { base.get_accName(&VARIANT::from(child)) }.ok()?;
                    let (column, label) = known_column(&name.to_string())?;
                    (column == logical).then_some(label)
                })
                .unwrap_or(COLUMN_NAMES[logical]);
        }
        COLUMN_NAMES[logical]
    }

    fn selected_column(&self) -> Option<usize> {
        let value = unsafe { GetPropW(self.life.header(), SORT_COLUMN) }.0 as usize;
        (1..=4).contains(&value).then(|| value - 1)
    }

    fn priority_sort(&self) -> bool {
        unsafe { GetPropW(self.life.header(), SORT_COLUMN) }.0 as usize == PRIORITY_SORT
    }

    fn focused_column(&self) -> Option<usize> {
        if unsafe { GetFocus() } != self.life.header() {
            return None;
        }
        let focused = unsafe {
            SendMessageW(
                self.life.header(),
                HDM_GETFOCUSEDITEM,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
        }
        .0;
        (0..4).contains(&focused).then_some(focused as usize)
    }
}

impl HeaderAccessible_Impl {
    fn child_object(&self, id: i32) -> windows::core::Result<IAccessible> {
        self.life.check()?;
        if !(1..=4).contains(&id) {
            return Err(E_INVALIDARG.into());
        }
        let parent = if let Some(parent) = &self.parent {
            parent.clone()
        } else {
            AgileReference::new(&self.to_interface::<IAccessible>())?
        };
        Ok(HeaderAccessible {
            base: self.base.clone(),
            life: self.life.clone(),
            child: id,
            parent: Some(parent),
        }
        .into())
    }

    fn wrap_navigation(&self, value: VARIANT) -> windows::core::Result<VARIANT> {
        if value.vt() == VT_I4 {
            let id = i32::try_from(&value)?;
            if (1..=4).contains(&id) {
                let dispatch: IDispatch = self.child_object(id)?.cast()?;
                return Ok(dispatch.into());
            }
        }
        Ok(value)
    }
}

impl IOleWindow_Impl for HeaderAccessible_Impl {
    fn GetWindow(&self) -> windows::core::Result<HWND> {
        self.life.check()?;
        Ok(self.life.header())
    }
    fn ContextSensitiveHelp(&self, enter: windows::core::BOOL) -> windows::core::Result<()> {
        self.life.check()?;
        if let Ok(window) = self.base()?.cast::<IOleWindow>() {
            unsafe { window.ContextSensitiveHelp(enter.as_bool()) }
        } else {
            Err(E_NOTIMPL.into())
        }
    }
}

impl IServiceProvider_Impl for HeaderAccessible_Impl {
    fn QueryService(
        &self,
        service: *const GUID,
        iid: *const GUID,
        object: *mut *mut core::ffi::c_void,
    ) -> windows::core::Result<()> {
        self.life.check()?;
        if object.is_null() || service.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            object.write(std::ptr::null_mut());
        }
        if unsafe { *service } != IAccessibleEx::IID {
            return Err(E_NOINTERFACE.into());
        }
        unsafe { self.QueryInterface(iid, object).ok() }
    }
}

impl IAccessibleEx_Impl for HeaderAccessible_Impl {
    fn GetObjectForChild(&self, child: i32) -> windows::core::Result<IAccessibleEx> {
        self.life.check()?;
        if child == 0 {
            return Ok(self.to_interface::<IAccessibleEx>());
        }
        if self.child != 0 {
            return Err(E_INVALIDARG.into());
        }
        self.child_object(child)?.cast()
    }
    fn GetIAccessiblePair(
        &self,
        accessible: OutRef<'_, IAccessible>,
        child: *mut i32,
    ) -> windows::core::Result<()> {
        self.life.check()?;
        if child.is_null() {
            return Err(E_POINTER.into());
        }
        accessible.write(Some(self.to_interface::<IAccessible>()))?;
        unsafe {
            child.write(0);
        }
        Ok(())
    }
    fn GetRuntimeId(&self) -> windows::core::Result<*mut SAFEARRAY> {
        self.life.check()?;
        let logical = if self.child == 0 {
            0
        } else {
            self.logical(&VARIANT::from(0))? + 1
        };
        let identity = [
            UiaAppendRuntimeId as i32,
            self.life.header as i32,
            ((self.life.header as u64) >> 32) as i32,
            logical as i32,
        ];
        let array = unsafe { SafeArrayCreateVector(VT_I4, 0, identity.len() as u32) };
        if array.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        let mut data = std::ptr::null_mut();
        if let Err(error) = unsafe { SafeArrayAccessData(array, &mut data) } {
            unsafe {
                let _ = SafeArrayDestroy(array);
            }
            return Err(error);
        }
        unsafe {
            std::ptr::copy_nonoverlapping(identity.as_ptr(), data.cast::<i32>(), identity.len());
        }
        if let Err(error) = unsafe { SafeArrayUnaccessData(array) } {
            unsafe {
                let _ = SafeArrayDestroy(array);
            }
            return Err(error);
        }
        Ok(array)
    }
    fn ConvertReturnedElement(
        &self,
        provider: Ref<'_, IRawElementProviderSimple>,
    ) -> windows::core::Result<IAccessibleEx> {
        self.life.check()?;
        provider
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_POINTER))?
            .cast()
    }
}

impl IRawElementProviderSimple_Impl for HeaderAccessible_Impl {
    fn ProviderOptions(&self) -> windows::core::Result<ProviderOptions> {
        self.life.check()?;
        Ok(ProviderOptions_ServerSideProvider | ProviderOptions_UseComThreading)
    }
    fn GetPatternProvider(&self, pattern: UIA_PATTERN_ID) -> windows::core::Result<IUnknown> {
        self.life.check()?;
        if self.child > 0 && pattern == UIA_InvokePatternId {
            self.to_interface::<IInvokeProvider>().cast()
        } else {
            Err(E_NOINTERFACE.into())
        }
    }
    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> windows::core::Result<VARIANT> {
        self.life.check()?;
        let this = VARIANT::from(0);
        if property == UIA_AutomationIdPropertyId {
            let id = if self.child == 0 {
                "搜索结果_列标题"
            } else {
                [
                    "结果排序_名称",
                    "结果排序_目录",
                    "结果排序_大小",
                    "结果排序_修改时间",
                ][self.logical(&this)?]
            };
            return Ok(VARIANT::from(id));
        }
        if property == UIA_NamePropertyId {
            return Ok(self.get_accName(&this)?.into());
        }
        if property == UIA_ItemStatusPropertyId && self.child == 0 && self.priority_sort() {
            return Ok(VARIANT::from(PRIORITY_DESCRIPTION));
        }
        if property == UIA_ControlTypePropertyId {
            return Ok(VARIANT::from(if self.child == 0 {
                UIA_HeaderControlTypeId.0
            } else {
                UIA_HeaderItemControlTypeId.0
            }));
        }
        if property == UIA_IsControlElementPropertyId || property == UIA_IsContentElementPropertyId
        {
            return Ok(VARIANT::from(true));
        }
        if property == UIA_IsEnabledPropertyId {
            let state = self.get_accState(&this)?;
            return Ok(VARIANT::from(
                i32::try_from(&state)? & 1 /* STATE_SYSTEM_UNAVAILABLE */ == 0,
            ));
        }
        if property == UIA_IsKeyboardFocusablePropertyId {
            return Ok(VARIANT::from(self.child > 0));
        }
        if property == UIA_HasKeyboardFocusPropertyId {
            let focused = self.focused_column();
            return Ok(VARIANT::from(if self.child == 0 {
                (unsafe { GetFocus() }) == self.life.header()
            } else {
                focused == Some(self.logical(&this)?)
            }));
        }
        Ok(VARIANT::default())
    }
    fn HostRawElementProvider(&self) -> windows::core::Result<IRawElementProviderSimple> {
        self.life.check()?;
        if self.child == 0 {
            unsafe { UiaHostProviderFromHwnd(self.life.header()) }
        } else {
            Err(E_NOTIMPL.into())
        }
    }
}

impl IInvokeProvider_Impl for HeaderAccessible_Impl {
    fn Invoke(&self) -> windows::core::Result<()> {
        self.accDoDefaultAction(&VARIANT::from(0))
    }
}

impl IDispatch_Impl for HeaderAccessible_Impl {
    fn GetTypeInfoCount(&self) -> windows::core::Result<u32> {
        self.life.check()?;
        unsafe { self.base()?.GetTypeInfoCount() }
    }
    fn GetTypeInfo(&self, index: u32, locale: u32) -> windows::core::Result<ITypeInfo> {
        self.life.check()?;
        unsafe { self.base()?.GetTypeInfo(index, locale) }
    }
    fn GetIDsOfNames(
        &self,
        iid: *const GUID,
        names: *const PCWSTR,
        count: u32,
        locale: u32,
        ids: *mut i32,
    ) -> windows::core::Result<()> {
        self.life.check()?;
        unsafe { self.base()?.GetIDsOfNames(iid, names, count, locale, ids) }
    }
    fn Invoke(
        &self,
        member: i32,
        iid: *const GUID,
        locale: u32,
        flags: DISPATCH_FLAGS,
        params: *const DISPPARAMS,
        result: *mut VARIANT,
        exception: *mut EXCEPINFO,
        arg_error: *mut u32,
    ) -> windows::core::Result<()> {
        self.life.check()?;
        if iid.is_null() {
            return Err(E_POINTER.into());
        }
        if unsafe { *iid } != GUID::zeroed() {
            return Err(DISP_E_UNKNOWNINTERFACE.into());
        }
        // This explicit action interception remains valid even if a particular
        // standard proxy does not expose its type information.
        if member == DISPID_ACC_DODEFAULTACTION {
            if flags.0 & 1 == 0 {
                return Err(DISP_E_MEMBERNOTFOUND.into());
            }
            let this = VARIANT::from(0i32);
            let child = if params.is_null() {
                &this
            } else {
                let params = unsafe { &*params };
                if params.cNamedArgs != 0 {
                    return Err(DISP_E_NONAMEDARGS.into());
                }
                match params.cArgs {
                    0 => &this,
                    1 if !params.rgvarg.is_null() => unsafe { &*params.rgvarg },
                    _ => return Err(DISP_E_BADPARAMCOUNT.into()),
                }
            };
            self.accDoDefaultAction(child)?;
            if !result.is_null() {
                unsafe { result.write(VARIANT::default()) };
            }
            return Ok(());
        }
        // Invoke the standard IAccessible typelib against OUR vtable, never
        // against base. This preserves dual-interface property semantics and
        // lets oleaut32 own all DISPPARAMS coercion and VARIANT/BSTR lifetimes.
        let info = unsafe { self.base()?.GetTypeInfo(0, locale)? };
        let interface = self.as_interface::<IAccessible>();
        unsafe {
            DispInvoke(
                interface.as_raw(),
                &info,
                member,
                flags.0,
                params.cast_mut(),
                result,
                exception,
                arg_error,
            )
        }
    }
}

impl IAccessible_Impl for HeaderAccessible_Impl {
    fn accParent(&self) -> windows::core::Result<IDispatch> {
        self.life.check()?;
        if let Some(parent) = &self.parent {
            parent.resolve()?.cast()
        } else {
            unsafe { self.base()?.accParent() }
        }
    }
    fn accChildCount(&self) -> windows::core::Result<i32> {
        self.life.check()?;
        if self.child == 0 {
            unsafe { self.base()?.accChildCount() }
        } else {
            Ok(0)
        }
    }
    fn get_accChild(&self, child: &VARIANT) -> windows::core::Result<IDispatch> {
        let effective = self.effective_child(child)?;
        if self.child != 0 {
            return Err(E_INVALIDARG.into());
        }
        self.child_object(i32::try_from(&effective)?)?.cast()
    }
    fn get_accName(&self, child: &VARIANT) -> windows::core::Result<BSTR> {
        let effective = self.effective_child(child)?;
        let name = unsafe { self.base()?.get_accName(&effective)? };
        if self.child == 0 && i32::try_from(&effective)? == 0 && name.is_empty() {
            Ok(BSTR::from("搜索结果列标题"))
        } else {
            Ok(name)
        }
    }
    fn get_accValue(&self, child: &VARIANT) -> windows::core::Result<BSTR> {
        unsafe { self.base()?.get_accValue(&self.effective_child(child)?) }
    }
    fn get_accDescription(&self, child: &VARIANT) -> windows::core::Result<BSTR> {
        let effective = self.effective_child(child)?;
        let base = self.base()?;
        let mut text = unsafe { base.get_accDescription(&effective) }
            .unwrap_or_default()
            .to_string();
        if !text.is_empty() {
            text.push('。');
        }
        if self.priority_sort() {
            text.push_str(PRIORITY_DESCRIPTION);
        } else {
            let selected = self.selected_name(&base);
            text.push_str(&format!("当前按{selected}升序排序"));
        }
        if let Ok((_, name)) = self.column(child) {
            text.push_str(&format!("。默认动作是按{name}升序排序"));
        }
        Ok(BSTR::from(text))
    }
    fn get_accRole(&self, child: &VARIANT) -> windows::core::Result<VARIANT> {
        unsafe { self.base()?.get_accRole(&self.effective_child(child)?) }
    }
    fn get_accState(&self, child: &VARIANT) -> windows::core::Result<VARIANT> {
        let value = unsafe { self.base()?.get_accState(&self.effective_child(child)?) }?;
        if let Ok(column) = self.logical(child) {
            let mut state = i32::try_from(&value)?;
            state &= !(STATE_SYSTEM_FOCUSED as i32);
            if self.focused_column() == Some(column) {
                state |= STATE_SYSTEM_FOCUSED as i32;
            }
            Ok(state.into())
        } else {
            Ok(value)
        }
    }
    fn get_accHelp(&self, child: &VARIANT) -> windows::core::Result<BSTR> {
        unsafe { self.base()?.get_accHelp(&self.effective_child(child)?) }
    }
    fn get_accHelpTopic(&self, file: *mut BSTR, child: &VARIANT) -> windows::core::Result<i32> {
        unsafe {
            self.base()?
                .get_accHelpTopic(file, &self.effective_child(child)?)
        }
    }
    fn get_accKeyboardShortcut(&self, child: &VARIANT) -> windows::core::Result<BSTR> {
        unsafe {
            self.base()?
                .get_accKeyboardShortcut(&self.effective_child(child)?)
        }
    }
    fn accFocus(&self) -> windows::core::Result<VARIANT> {
        self.life.check()?;
        if let Some(column) = self.focused_column() {
            if self.child == 0 {
                for child in 1..=4 {
                    if self.logical(&VARIANT::from(child)) == Ok(column) {
                        return self.wrap_navigation(child.into());
                    }
                }
            } else if self.logical(&VARIANT::from(0)) == Ok(column) {
                return Ok(0i32.into());
            } else {
                return Ok(VARIANT::default());
            }
        }
        let value = unsafe { self.base()?.accFocus()? };
        if self.child == 0 {
            self.wrap_navigation(value)
        } else if value.vt() == VT_I4 && i32::try_from(&value)? == self.child {
            Ok(0i32.into())
        } else {
            Ok(VARIANT::default())
        }
    }
    fn accSelection(&self) -> windows::core::Result<VARIANT> {
        self.life.check()?;
        let value = unsafe { self.base()?.accSelection()? };
        if self.child == 0 {
            self.wrap_navigation(value)
        } else if value.vt() == VT_I4 && i32::try_from(&value)? == self.child {
            Ok(0i32.into())
        } else {
            Ok(VARIANT::default())
        }
    }
    fn get_accDefaultAction(&self, child: &VARIANT) -> windows::core::Result<BSTR> {
        let (_, name) = self.column(child)?;
        Ok(BSTR::from(format!("按{name}升序排序")))
    }
    fn accSelect(&self, flags: i32, child: &VARIANT) -> windows::core::Result<()> {
        if flags == 1 {
            let column = self.logical(child)?;
            if !unsafe { IsWindowVisible(self.life.header()).as_bool() } {
                return Err(Error::new(E_ACCESSDENIED, "列标题未显示，无法取得焦点"));
            }
            unsafe {
                let _ = SetFocus(Some(self.life.header()));
                SendMessageW(
                    self.life.header(),
                    HDM_SETFOCUSEDITEM,
                    Some(WPARAM(0)),
                    Some(LPARAM(column as isize)),
                );
            }
            if self.focused_column() != Some(column) {
                return Err(Error::new(E_FAIL, "列标题未能取得请求的实际焦点"));
            }
            let id = i32::try_from(&self.effective_child(child)?)?;
            unsafe { NotifyWinEvent(EVENT_OBJECT_FOCUS, self.life.header(), OBJID_CLIENT.0, id) };
            return Ok(());
        }
        unsafe { self.base()?.accSelect(flags, &self.effective_child(child)?) }
    }
    fn accLocation(
        &self,
        left: *mut i32,
        top: *mut i32,
        width: *mut i32,
        height: *mut i32,
        child: &VARIANT,
    ) -> windows::core::Result<()> {
        unsafe {
            self.base()?
                .accLocation(left, top, width, height, &self.effective_child(child)?)
        }
    }
    fn accNavigate(&self, direction: i32, start: &VARIANT) -> windows::core::Result<VARIANT> {
        let value = unsafe {
            self.base()?
                .accNavigate(direction, &self.effective_child(start)?)
        };
        self.wrap_navigation(value?)
    }
    fn accHitTest(&self, x: i32, y: i32) -> windows::core::Result<VARIANT> {
        self.life.check()?;
        let value = unsafe { self.base()?.accHitTest(x, y)? };
        if self.child == 0 {
            self.wrap_navigation(value)
        } else if value.vt() == VT_I4 && i32::try_from(&value)? == self.child {
            Ok(0i32.into())
        } else {
            Ok(VARIANT::default())
        }
    }
    fn accDoDefaultAction(&self, child: &VARIANT) -> windows::core::Result<()> {
        let column = self.logical(child)?;
        self.life.check()?;
        unsafe {
            PostMessageW(
                Some(self.life.owner()),
                self.life.sort_message,
                WPARAM(column),
                LPARAM(0),
            )
        }
        .map_err(|_| Error::new(E_FAIL, "无法将列排序操作交给主窗口"))
    }
    fn put_accName(&self, child: &VARIANT, value: &BSTR) -> windows::core::Result<()> {
        unsafe {
            self.base()?
                .put_accName(&self.effective_child(child)?, value)
        }
    }
    fn put_accValue(&self, child: &VARIANT, value: &BSTR) -> windows::core::Result<()> {
        unsafe {
            self.base()?
                .put_accValue(&self.effective_child(child)?, value)
        }
    }
}

struct InstalledHeader {
    accessible: IAccessible,
    provider: Option<IRawElementProviderSimple>,
    life: Arc<Lifetime>,
}

unsafe extern "system" fn header_subclass(
    header: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    if data == 0 {
        return unsafe { DefSubclassProc(header, message, wparam, lparam) };
    }
    let installed = data as *mut InstalledHeader;
    if message == WM_NCDESTROY {
        unsafe {
            let life = Arc::clone(&(*installed).life);
            life.alive.store(false, Ordering::Release);
            let _ = RemovePropW(header, INSTANCE);
            let _ = RemovePropW(header, SORT_COLUMN);
            let _ = RemovePropW(header, CREATOR_THREAD);
            let _ = RemovePropW(header, CALLBACK_THREAD);
            let _ = RemoveWindowSubclass(header, Some(header_subclass), SUBCLASS_ID);
            let result = DefSubclassProc(header, message, wparam, lparam);
            drop(Box::from_raw(installed));
            return result;
        }
    }
    if message == WM_GETOBJECT {
        if lparam.0 as i32 == OBJID_CLIENT.0 {
            let object = unsafe { (*installed).accessible.clone() };
            return unsafe { LresultFromObject(&IAccessible::IID, wparam, &object) };
        }
        if lparam.0 as i32 == UiaRootObjectId {
            let provider = unsafe { (*installed).provider.clone() };
            if let Some(provider) = provider {
                return unsafe { UiaReturnRawElementProvider(header, wparam, lparam, &provider) };
            }
            return LRESULT(0);
        }
    }
    unsafe { DefSubclassProc(header, message, wparam, lparam) }
}

/// # Safety
/// Both HWNDs must belong to this UI thread and apartment. The apartment must
/// outlive header destruction; owner handles only logical columns 0..=3.
pub unsafe fn install(
    header: windows_sys::Win32::Foundation::HWND,
    owner: windows_sys::Win32::Foundation::HWND,
    sort_message: u32,
) -> Result<()> {
    let header = HWND(header);
    let owner = HWND(owner);
    ensure!(
        (WM_APP..0xC000).contains(&sort_message),
        "列排序消息必须使用本程序的WM_APP范围"
    );
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(header, Some(&mut pid)) };
    ensure!(
        thread == unsafe { GetCurrentThreadId() }
            && pid == unsafe { GetCurrentProcessId() }
            && unsafe { GetWindowThreadProcessId(owner, None) } == thread
            && unsafe { IsChild(owner, header).as_bool() },
        "只能为当前UI线程的实际列标题安装无障碍动作"
    );
    let mut class = [0u16; 64];
    let len = unsafe { GetClassNameW(header, &mut class) };
    ensure!(
        len > 0 && String::from_utf16_lossy(&class[..len as usize]) == "SysHeader32",
        "目标不是实际列标题控件"
    );
    ensure!(
        unsafe { GetPropW(header, INSTANCE) }.is_invalid(),
        "列标题无障碍已经安装"
    );
    let mut raw = std::ptr::null_mut();
    unsafe { CreateStdAccessibleObject(header, OBJID_CLIENT.0, &IAccessible::IID, &mut raw) }
        .context("无法读取原生列标题的标准无障碍属性")?;
    let base = unsafe { IAccessible::from_raw(raw) };
    ensure!(
        unsafe { base.accChildCount()? } == 4,
        "实际列标题子项数量不是四列"
    );
    let life = Arc::new(Lifetime {
        header: header.0 as usize,
        owner: owner.0 as usize,
        thread: unsafe { GetCurrentThreadId() },
        sort_message,
        token: AtomicUsize::new(0),
        alive: AtomicBool::new(true),
    });
    let accessible: IAccessible = HeaderAccessible {
        base: AgileReference::new(&base).context("无法安全保存标准列标题COM引用")?,
        life: life.clone(),
        child: 0,
        parent: None,
    }
    .into();
    let installed = Box::new(InstalledHeader {
        accessible,
        provider: None,
        life: life.clone(),
    });
    let pointer = Box::into_raw(installed);
    life.token.store(pointer as usize, Ordering::Release);
    let result = (|| -> Result<()> {
        unsafe {
            SetPropW(header, INSTANCE, Some(HANDLE(pointer.cast())))
                .context("无法记录列标题无障碍实例")?;
            SetPropW(
                header,
                CREATOR_THREAD,
                Some(HANDLE(life.thread as usize as *mut _)),
            )
            .context("无法记录列标题UI线程")?;
            SetPropW(
                header,
                SORT_COLUMN,
                Some(HANDLE(std::ptr::without_provenance_mut(1))),
            )
            .context("无法记录当前真实排序列")?;
            (*pointer).provider = Some(
                UiaProviderFromIAccessible(&(*pointer).accessible, 0, 0)
                    .context("无法建立列标题的UIA无障碍桥接")?,
            );
            ensure!(
                SetWindowSubclass(header, Some(header_subclass), SUBCLASS_ID, pointer as usize)
                    .as_bool(),
                "无法安装列标题无障碍消息处理"
            );
        }
        Ok(())
    })();
    if result.is_err() {
        life.alive.store(false, Ordering::Release);
        unsafe {
            let _ = RemovePropW(header, INSTANCE);
            let _ = RemovePropW(header, SORT_COLUMN);
            let _ = RemovePropW(header, CREATOR_THREAD);
            let _ = RemovePropW(header, CALLBACK_THREAD);
            drop(Box::from_raw(pointer));
        }
    }
    result
}

/// # Safety
/// Call on the owning UI thread. None indicates grouped priority sorting.
pub unsafe fn set_sort_column(
    header: windows_sys::Win32::Foundation::HWND,
    logical: Option<usize>,
) -> Result<()> {
    ensure!(
        logical.is_none_or(|column| column < 4),
        "列排序标识超出四列范围"
    );
    let header = HWND(header);
    ensure!(
        !unsafe { GetPropW(header, INSTANCE) }.is_invalid(),
        "列标题无障碍尚未安装或已经关闭"
    );
    let value = logical.map_or(PRIORITY_SORT, |column| column + 1);
    unsafe { SetPropW(header, SORT_COLUMN, Some(HANDLE(value as *mut _))) }
        .context("无法更新列标题的真实排序状态")?;
    for child in 0..=4 {
        unsafe {
            NotifyWinEvent(
                EVENT_OBJECT_DESCRIPTIONCHANGE,
                header,
                OBJID_CLIENT.0,
                child,
            )
        };
    }
    Ok(())
}

/// # Safety
/// Call on the header's owning UI thread after changing both column captions.
pub(crate) unsafe fn notify_column_labels_changed(header: windows_sys::Win32::Foundation::HWND) {
    let header = HWND(header);
    for child in [2, 3] {
        unsafe { NotifyWinEvent(EVENT_OBJECT_NAMECHANGE, header, OBJID_CLIENT.0, child) };
    }
    for child in 0..=4 {
        unsafe {
            NotifyWinEvent(
                EVENT_OBJECT_DESCRIPTIONCHANGE,
                header,
                OBJID_CLIENT.0,
                child,
            )
        };
    }
}
