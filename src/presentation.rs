//! Visible, synchronous first-viewport paint fence. The caller must not hold
//! App's RefCell borrow or an Index lock while invoking redraw().
use serde::Serialize;
use std::cell::Cell;
use std::ptr::null;
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::{Dwm::DwmFlush, Gdi::*},
    UI::{Controls::*, WindowsAndMessaging::*},
};

#[derive(Clone, Copy, Default)]
struct Observed {
    owner: usize,
    first: usize,
    end: usize,
    calls: u64,
    failed: u64,
    borrow_rejected: u64,
    columns: u32,
}

thread_local! {
    static FRAME: Cell<Option<Observed>> = const { Cell::new(None) };
}

pub(crate) fn active(owner: HWND) -> bool {
    FRAME.with(|frame| {
        frame
            .get()
            .is_some_and(|state| state.owner == owner as usize)
    })
}

pub(crate) fn cell_serviced(owner: HWND, row: usize, column: i32, supplied: bool) {
    FRAME.with(|frame| {
        let Some(mut state) = frame.get() else { return };
        if state.owner != owner as usize || row < state.first || row >= state.end {
            return;
        }
        state.calls = state.calls.saturating_add(1);
        if supplied && (0..4).contains(&column) {
            state.columns |= 1 << column;
        } else {
            state.failed = state.failed.saturating_add(1);
        }
        frame.set(Some(state));
    });
}

// Conservative marker: no NMHDR pointer dereference is needed when App could
// not be borrowed during a nested notification in this frame.
pub(crate) fn notification_unavailable(owner: HWND) {
    FRAME.with(|frame| {
        if let Some(mut state) = frame.get()
            && state.owner == owner as usize
        {
            state.borrow_rejected = state.borrow_rejected.saturating_add(1);
            frame.set(Some(state));
        }
    });
}

struct FrameGuard;
impl Drop for FrameGuard {
    fn drop(&mut self) {
        FRAME.with(|frame| frame.set(None));
    }
}

#[derive(Default, Serialize)]
pub(crate) struct Completion {
    pub completed: bool,
    pub visible: bool,
    pub list_count_match: bool,
    pub viewport_match: bool,
    pub list_redraw_success: bool,
    pub status_redraw_success: bool,
    pub gdi_flush_success: bool,
    pub provider_calls: u64,
    pub provider_failed_calls: u64,
    pub provider_placeholder_calls: u64,
    pub provider_borrow_rejections: u64,
    pub provider_columns_mask: u32,
    pub provider_verified: bool,
    pub dwm_flush_called: bool,
    pub dwm_flush_hresult: Option<i32>,
    pub dwm_flush_success: bool,
    pub first_visible_row: usize,
    pub visible_row_end: usize,
    pub observed_list_count: Option<usize>,
}

/// All runs use this same explicit redraw. DWM's extra presentation wait is
/// diagnostic only and can conservatively include an additional frame.
pub(crate) unsafe fn redraw(
    owner: HWND,
    list: HWND,
    status: HWND,
    expected_count: usize,
    diagnostic_wait: bool,
) -> Completion {
    unsafe {
        let mut result = Completion::default();
        if active(owner)
            || owner.is_null()
            || list.is_null()
            || status.is_null()
            || GetParent(list) != owner
            || GetParent(status) != owner
            || IsWindowVisible(owner) == 0
            || IsIconic(owner) != 0
            || IsWindowVisible(list) == 0
            || IsWindowVisible(status) == 0
        {
            return result;
        }
        let mut client = std::mem::zeroed();
        if GetClientRect(list, &mut client) == 0
            || client.right <= client.left
            || client.bottom <= client.top
        {
            return result;
        }
        let first = SendMessageW(list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
        let page = SendMessageW(list, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize;
        let end = first
            .saturating_add(page.saturating_add(2))
            .min(expected_count);
        result.first_visible_row = first;
        result.visible_row_end = end;
        FRAME.with(|frame| {
            frame.set(Some(Observed {
                owner: owner as usize,
                first,
                end,
                ..Default::default()
            }))
        });
        let _frame = FrameGuard;
        // Explicitly invalidate visible virtual rows too. This requests real
        // owner-data callbacks rather than treating a model/count update as a
        // completed paint. No N-row materialization or first-row pre-read.
        if end > first {
            SendMessageW(list, LVM_REDRAWITEMS, first, (end - 1) as isize);
        }
        result.list_redraw_success = RedrawWindow(
            list,
            null(),
            std::ptr::null_mut(),
            RDW_INVALIDATE | RDW_ERASE | RDW_UPDATENOW | RDW_ALLCHILDREN,
        ) != 0;
        result.status_redraw_success = RedrawWindow(
            status,
            null(),
            std::ptr::null_mut(),
            RDW_INVALIDATE | RDW_ERASE | RDW_UPDATENOW,
        ) != 0;
        result.gdi_flush_success = GdiFlush() != 0;
        let observation = FRAME.with(|frame| frame.get().unwrap_or_default());
        result.provider_calls = observation.calls;
        result.provider_failed_calls = observation
            .failed
            .saturating_add(observation.borrow_rejected);
        result.provider_placeholder_calls = observation.failed;
        result.provider_borrow_rejections = observation.borrow_rejected;
        result.provider_columns_mask = observation.columns;
        result.provider_verified =
            result.provider_failed_calls == 0 && (expected_count == 0 || observation.calls > 0);
        if diagnostic_wait
            && result.list_redraw_success
            && result.status_redraw_success
            && result.gdi_flush_success
            && result.provider_verified
        {
            result.dwm_flush_called = true;
            let code = DwmFlush();
            result.dwm_flush_hresult = Some(code);
            result.dwm_flush_success = code == 0;
        }
        // Synchronous DWM/native calls may service sent messages. Include any
        // failed owner-data request during the whole fence, not a later probe.
        let count = SendMessageW(list, LVM_GETITEMCOUNT, 0, 0);
        result.observed_list_count = usize::try_from(count).ok();
        result.list_count_match = result.observed_list_count == Some(expected_count);
        result.visible = IsWindowVisible(owner) != 0
            && IsIconic(owner) == 0
            && IsWindowVisible(list) != 0
            && IsWindowVisible(status) != 0;
        let mut after_client = std::mem::zeroed();
        result.viewport_match = GetClientRect(list, &mut after_client) != 0
            && after_client.left == client.left
            && after_client.right == client.right
            && after_client.top == client.top
            && after_client.bottom == client.bottom
            && SendMessageW(list, LVM_GETTOPINDEX, 0, 0).max(0) as usize == first;
        let observation = FRAME.with(|frame| frame.get().unwrap_or_default());
        result.provider_calls = observation.calls;
        result.provider_failed_calls = observation
            .failed
            .saturating_add(observation.borrow_rejected);
        result.provider_placeholder_calls = observation.failed;
        result.provider_borrow_rejections = observation.borrow_rejected;
        result.provider_columns_mask = observation.columns;
        result.provider_verified =
            result.provider_failed_calls == 0 && (expected_count == 0 || observation.calls > 0);
        result.completed = result.visible
            && result.list_count_match
            && result.viewport_match
            && result.list_redraw_success
            && result.status_redraw_success
            && result.gdi_flush_success
            && result.provider_verified
            && (!diagnostic_wait || result.dwm_flush_success);
        result
    }
}
