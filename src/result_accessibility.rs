//! The virtual report has one shared result order. A UIA grid cell addresses
//! that order directly, without the Win32 ListView proxy's cross-process
//! messages or enumerating the other result rows.
#![allow(non_snake_case)]

use anyhow::{Context, Result, ensure};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use quick_search::engine::Index;
use windows::{
    Win32::{
        Foundation::*,
        System::{
            Com::SAFEARRAY,
            Ole::{
                SafeArrayAccessData, SafeArrayCreateVector, SafeArrayDestroy, SafeArrayUnaccessData,
            },
            Threading::GetCurrentThreadId,
            Variant::{VARIANT, VT_I4},
        },
        UI::{
            Accessibility::*,
            Controls::{LVM_ENSUREVISIBLE, LVM_GETCOUNTPERPAGE, LVM_GETTOPINDEX},
            Input::KeyboardAndMouse::SetFocus,
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::{AgileReference, Error, HRESULT, IUnknown, IUnknownImpl, Interface, implement},
};

const SUBCLASS_ID: usize = 0x5747_5244;
const COLUMNS: i32 = 4;
const PROVIDER_OPTIONS: ProviderOptions =
    ProviderOptions(ProviderOptions_ServerSideProvider.0 | ProviderOptions_UseComThreading.0);

fn unavailable() -> Error {
    Error::from_hresult(HRESULT(UIA_E_ELEMENTNOTAVAILABLE as i32))
}

#[derive(Default)]
struct View {
    ids: Arc<Vec<u32>>,
    revision: u64,
    serial: u64,
    applications: Option<Arc<crate::search_category::ApplicationIndex>>,
}

struct State {
    list: usize,
    thread: u32,
    alive: AtomicBool,
    index: Arc<RwLock<Index>>,
    index_revision: Arc<AtomicU64>,
    view: Mutex<View>,
}

impl State {
    fn list(&self) -> windows::core::Result<HWND> {
        if unsafe { GetCurrentThreadId() } != self.thread {
            return Err(RPC_E_WRONG_THREAD.into());
        }
        if !self.alive.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        Ok(HWND(self.list as *mut _))
    }

    fn view(&self) -> windows::core::Result<std::sync::MutexGuard<'_, View>> {
        self.list()?;
        self.view.try_lock().map_err(|_| unavailable())
    }
}

#[derive(Clone)]
pub struct ResultAccessibility(Arc<State>);

impl ResultAccessibility {
    pub fn publish(
        &self,
        ids: Arc<Vec<u32>>,
        revision: u64,
        applications: Option<Arc<crate::search_category::ApplicationIndex>>,
    ) {
        if let Ok(mut view) = self.0.view() {
            view.ids = ids;
            view.revision = revision;
            view.applications = applications;
            view.serial = view.serial.wrapping_add(1);
        }
    }
}

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot,
    IGridProvider,
    Agile = false
)]
struct Grid {
    state: Arc<State>,
}

impl IRawElementProviderSimple_Impl for Grid_Impl {
    fn ProviderOptions(&self) -> windows::core::Result<ProviderOptions> {
        self.state.list()?;
        Ok(PROVIDER_OPTIONS | ProviderOptions_OverrideProvider)
    }

    fn GetPatternProvider(&self, pattern: UIA_PATTERN_ID) -> windows::core::Result<IUnknown> {
        self.state.list()?;
        if pattern == UIA_GridPatternId {
            self.to_interface::<IGridProvider>().cast()
        } else {
            Err(E_NOINTERFACE.into())
        }
    }

    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> windows::core::Result<VARIANT> {
        self.state.list()?;
        Ok(if property == UIA_NamePropertyId {
            VARIANT::from("搜索结果")
        } else if property == UIA_AutomationIdPropertyId {
            VARIANT::from("1005")
        } else if property == UIA_ControlTypePropertyId {
            VARIANT::from(UIA_DataGridControlTypeId.0)
        } else {
            VARIANT::default()
        })
    }

    fn HostRawElementProvider(&self) -> windows::core::Result<IRawElementProviderSimple> {
        unsafe { UiaHostProviderFromHwnd(self.state.list()?) }
    }
}

impl IGridProvider_Impl for Grid_Impl {
    fn GetItem(&self, row: i32, column: i32) -> windows::core::Result<IRawElementProviderSimple> {
        let _operation =
            crate::supervisor::track_operation(crate::supervisor::WorkerOperation::GridGetItem);
        let view = self.state.view()?;
        if row < 0 || row as usize >= view.ids.len() || !(0..COLUMNS).contains(&column) {
            return Err(E_INVALIDARG.into());
        }
        let serial = view.serial;
        drop(view);
        let parent = AgileReference::new(&self.to_interface::<IRawElementProviderSimple>())?;
        Ok(Cell {
            state: Arc::clone(&self.state),
            parent,
            serial,
            row,
            column,
        }
        .into())
    }

    fn RowCount(&self) -> windows::core::Result<i32> {
        Ok(self.state.view()?.ids.len().min(i32::MAX as usize) as i32)
    }

    fn ColumnCount(&self) -> windows::core::Result<i32> {
        self.state.list()?;
        Ok(COLUMNS)
    }
}

impl IRawElementProviderFragment_Impl for Grid_Impl {
    fn Navigate(&self, _: NavigateDirection) -> windows::core::Result<IRawElementProviderFragment> {
        Err(E_NOINTERFACE.into())
    }

    fn GetRuntimeId(&self) -> windows::core::Result<*mut SAFEARRAY> {
        self.state.list()?;
        Ok(std::ptr::null_mut())
    }

    fn BoundingRectangle(&self) -> windows::core::Result<UiaRect> {
        let mut rect = RECT::default();
        unsafe { GetWindowRect(self.state.list()?, &mut rect)? };
        Ok(UiaRect {
            left: rect.left.into(),
            top: rect.top.into(),
            width: (rect.right - rect.left).into(),
            height: (rect.bottom - rect.top).into(),
        })
    }

    fn GetEmbeddedFragmentRoots(&self) -> windows::core::Result<*mut SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> windows::core::Result<()> {
        unsafe { SetFocus(Some(self.state.list()?))? };
        Ok(())
    }

    fn FragmentRoot(&self) -> windows::core::Result<IRawElementProviderFragmentRoot> {
        self.state.list()?;
        Ok(self.to_interface())
    }
}

impl IRawElementProviderFragmentRoot_Impl for Grid_Impl {
    fn ElementProviderFromPoint(
        &self,
        _: f64,
        _: f64,
    ) -> windows::core::Result<IRawElementProviderFragment> {
        Err(E_NOINTERFACE.into())
    }

    fn GetFocus(&self) -> windows::core::Result<IRawElementProviderFragment> {
        Err(E_NOINTERFACE.into())
    }
}

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IGridItemProvider,
    IScrollItemProvider,
    Agile = false
)]
struct Cell {
    state: Arc<State>,
    parent: AgileReference<IRawElementProviderSimple>,
    serial: u64,
    row: i32,
    column: i32,
}

impl Cell {
    fn entry(&self) -> windows::core::Result<(usize, u64)> {
        let view = self.state.view()?;
        if view.serial != self.serial {
            return Err(unavailable());
        }
        Ok((view.ids[self.row as usize] as usize, view.revision))
    }

    fn text(&self) -> windows::core::Result<String> {
        let _operation =
            crate::supervisor::track_operation(crate::supervisor::WorkerOperation::GridCellRead);
        let view = self.state.view()?;
        if view.serial != self.serial {
            return Err(unavailable());
        }
        let id = view.ids[self.row as usize] as usize;
        if let Some(index) = &view.applications {
            return crate::ui::result_cell_text(index, id, self.column, true)
                .ok_or_else(unavailable);
        }
        let revision = view.revision;
        drop(view);
        let index = self.state.index.try_read().map_err(|_| unavailable())?;
        if self.state.index_revision.load(Ordering::Acquire) != revision {
            return Err(unavailable());
        }
        crate::ui::result_cell_text(&index, id, self.column, false).ok_or_else(unavailable)
    }

    fn bounds(&self) -> windows::core::Result<UiaRect> {
        use windows::Win32::UI::Controls::{LVIR_BOUNDS, LVM_GETCOLUMNWIDTH, LVM_GETSUBITEMRECT};
        use windows_sys::Win32::Graphics::Gdi::MapWindowPoints;

        self.entry()?;
        let list = self.state.list()?;
        if !unsafe { IsWindowVisible(list).as_bool() } {
            return Ok(UiaRect::default());
        }
        let send = |message, w, l| unsafe {
            SendMessageW(list, message, Some(WPARAM(w)), Some(LPARAM(l))).0
        };
        let first = send(LVM_GETTOPINDEX, 0, 0);
        let count = send(LVM_GETCOUNTPERPAGE, 0, 0);
        if (self.row as isize) < first || self.row as isize > first + count {
            return Ok(UiaRect::default());
        }
        let mut rect = RECT {
            left: LVIR_BOUNDS as i32,
            top: self.column,
            ..Default::default()
        };
        if send(
            LVM_GETSUBITEMRECT,
            self.row as usize,
            (&mut rect as *mut RECT) as isize,
        ) == 0
        {
            return Ok(UiaRect::default());
        }
        if self.column == 0 {
            rect.right = rect.left + send(LVM_GETCOLUMNWIDTH, 0, 0) as i32;
        }
        let mut viewport = RECT::default();
        unsafe { GetClientRect(list, &mut viewport)? };
        if rect.right <= viewport.left
            || rect.left >= viewport.right
            || rect.bottom <= viewport.top
            || rect.top >= viewport.bottom
        {
            return Ok(UiaRect::default());
        }
        unsafe {
            MapWindowPoints(
                list.0,
                std::ptr::null_mut(),
                (&mut rect as *mut RECT).cast(),
                2,
            )
        };
        Ok(UiaRect {
            left: rect.left.into(),
            top: rect.top.into(),
            width: (rect.right - rect.left).into(),
            height: (rect.bottom - rect.top).into(),
        })
    }
}

impl IRawElementProviderSimple_Impl for Cell_Impl {
    fn ProviderOptions(&self) -> windows::core::Result<ProviderOptions> {
        self.entry()?;
        Ok(PROVIDER_OPTIONS)
    }

    fn GetPatternProvider(&self, pattern: UIA_PATTERN_ID) -> windows::core::Result<IUnknown> {
        self.entry()?;
        if pattern == UIA_GridItemPatternId {
            self.to_interface::<IGridItemProvider>().cast()
        } else if pattern == UIA_ScrollItemPatternId {
            self.to_interface::<IScrollItemProvider>().cast()
        } else {
            Err(E_NOINTERFACE.into())
        }
    }

    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> windows::core::Result<VARIANT> {
        self.entry()?;
        Ok(if property == UIA_NamePropertyId {
            VARIANT::from(self.text()?.as_str())
        } else if property == UIA_AutomationIdPropertyId {
            VARIANT::from(format!("搜索结果_行{}_列{}", self.row, self.column).as_str())
        } else if property == UIA_ControlTypePropertyId {
            VARIANT::from(UIA_TextControlTypeId.0)
        } else if property == UIA_ProcessIdPropertyId {
            VARIANT::from(std::process::id() as i32)
        } else if property == UIA_IsOffscreenPropertyId {
            VARIANT::from(self.bounds()?.width <= 0.0)
        } else if property == UIA_IsControlElementPropertyId
            || property == UIA_IsContentElementPropertyId
        {
            VARIANT::from(true)
        } else {
            VARIANT::default()
        })
    }

    fn HostRawElementProvider(&self) -> windows::core::Result<IRawElementProviderSimple> {
        Err(E_NOINTERFACE.into())
    }
}

impl IRawElementProviderFragment_Impl for Cell_Impl {
    fn Navigate(
        &self,
        direction: NavigateDirection,
    ) -> windows::core::Result<IRawElementProviderFragment> {
        self.entry()?;
        if direction == NavigateDirection_Parent {
            self.parent.resolve()?.cast()
        } else {
            Err(E_NOINTERFACE.into())
        }
    }

    fn GetRuntimeId(&self) -> windows::core::Result<*mut SAFEARRAY> {
        self.entry()?;
        let id = [
            UiaAppendRuntimeId as i32,
            self.serial as i32,
            (self.serial >> 32) as i32,
            self.row,
            self.column,
        ];
        let array = unsafe { SafeArrayCreateVector(VT_I4, 0, id.len() as u32) };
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
        unsafe { std::ptr::copy_nonoverlapping(id.as_ptr(), data.cast::<i32>(), id.len()) };
        if let Err(error) = unsafe { SafeArrayUnaccessData(array) } {
            unsafe {
                let _ = SafeArrayDestroy(array);
            }
            return Err(error);
        }
        Ok(array)
    }

    fn BoundingRectangle(&self) -> windows::core::Result<UiaRect> {
        self.bounds()
    }

    fn GetEmbeddedFragmentRoots(&self) -> windows::core::Result<*mut SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn FragmentRoot(&self) -> windows::core::Result<IRawElementProviderFragmentRoot> {
        self.entry()?;
        self.parent.resolve()?.cast()
    }
}

impl IGridItemProvider_Impl for Cell_Impl {
    fn Row(&self) -> windows::core::Result<i32> {
        self.entry()?;
        Ok(self.row)
    }

    fn Column(&self) -> windows::core::Result<i32> {
        self.entry()?;
        Ok(self.column)
    }

    fn RowSpan(&self) -> windows::core::Result<i32> {
        self.entry()?;
        Ok(1)
    }

    fn ColumnSpan(&self) -> windows::core::Result<i32> {
        self.entry()?;
        Ok(1)
    }

    fn ContainingGrid(&self) -> windows::core::Result<IRawElementProviderSimple> {
        self.entry()?;
        self.parent.resolve()
    }
}

impl IScrollItemProvider_Impl for Cell_Impl {
    fn ScrollIntoView(&self) -> windows::core::Result<()> {
        self.entry()?;
        let result = unsafe {
            SendMessageW(
                self.state.list()?,
                LVM_ENSUREVISIBLE,
                Some(WPARAM(self.row as usize)),
                Some(LPARAM(0)),
            )
        };
        if result.0 == 0 && self.bounds()?.width == 0.0 {
            return Err(E_FAIL.into());
        }
        Ok(())
    }
}

struct Installed {
    provider: IRawElementProviderSimple,
    state: Arc<State>,
}

unsafe extern "system" fn list_subclass(
    list: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let installed = data as *mut Installed;
    if message == WM_GETOBJECT && l.0 as i32 == UiaRootObjectId {
        let provider = unsafe { (*installed).provider.clone() };
        return unsafe { UiaReturnRawElementProvider(list, w, l, &provider) };
    }
    if message == WM_NCDESTROY {
        let installed = unsafe { Box::from_raw(installed) };
        installed.state.alive.store(false, Ordering::Release);
        unsafe {
            let _ = RemoveWindowSubclass(list, Some(list_subclass), id);
        }
        let result = unsafe { DefSubclassProc(list, message, w, l) };
        unsafe {
            let _ = UiaDisconnectProvider(&installed.provider);
        }
        return result;
    }
    unsafe { DefSubclassProc(list, message, w, l) }
}

/// Attach on the list's owning UI thread after initializing its COM apartment.
pub unsafe fn install(
    list: windows_sys::Win32::Foundation::HWND,
    index: Arc<RwLock<Index>>,
    index_revision: Arc<AtomicU64>,
) -> Result<ResultAccessibility> {
    let list = HWND(list);
    let thread = unsafe { GetCurrentThreadId() };
    ensure!(
        unsafe { GetWindowThreadProcessId(list, None) } == thread,
        "结果列表不属于当前无障碍线程"
    );
    let state = Arc::new(State {
        list: list.0 as usize,
        thread,
        alive: AtomicBool::new(true),
        index,
        index_revision,
        view: Mutex::new(View::default()),
    });
    let provider = Grid {
        state: state.clone(),
    }
    .into();
    let installed = Box::into_raw(Box::new(Installed {
        provider,
        state: state.clone(),
    }));
    if !unsafe {
        SetWindowSubclass(list, Some(list_subclass), SUBCLASS_ID, installed as usize).as_bool()
    } {
        drop(unsafe { Box::from_raw(installed) });
        return Err(Error::from_win32()).context("无法附加结果列表的直接无障碍 Grid");
    }
    Ok(ResultAccessibility(state))
}
