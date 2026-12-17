//! Only the WebView UI thread registers and inspects viewer HWNDs.
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    sync::atomic::{AtomicBool, Ordering},
};
use tauri::WebviewWindow;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS},
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_MENU, VK_SHIFT},
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            BeginDeferWindowPos, DeferWindowPos, EndDeferWindowPos, GetWindowRect, IsIconic,
            IsWindowVisible, IsZoomed, SetWindowPos, ShowWindow, SC_MINIMIZE, SIZE_MINIMIZED,
            SIZE_RESTORED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_MINIMIZE,
            SW_SHOWNOACTIVATE, WA_ACTIVE, WA_CLICKACTIVE, WINDOWPOS, WM_ACTIVATE, WM_ENTERSIZEMOVE,
            WM_EXITSIZEMOVE, WM_NCDESTROY, WM_SIZE, WM_SIZING, WM_SYSCOMMAND, WM_WINDOWPOSCHANGED,
            WM_WINDOWPOSCHANGING,
        },
    },
};

pub(crate) static MAGNETIC_SNAP: AtomicBool = AtomicBool::new(true);
const THRESHOLD: i32 = 16;
const SUBCLASS: usize = 1;
thread_local! {
    static VIEWERS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
    static DETACH_KEYS: RefCell<Vec<(HWND, DetachKey)>> = const { RefCell::new(Vec::new()) };
    static DRAG: RefCell<Option<Drag>> = const { RefCell::new(None) };
    static MOVING_GROUP: Cell<bool> = const { Cell::new(false) };
    static LAST_NORMAL: RefCell<Vec<Member>> = const { RefCell::new(Vec::new()) };
    static MINIMIZED_GROUPS: RefCell<Vec<Vec<HWND>>> = const { RefCell::new(Vec::new()) };
    static SYNCING_STATE: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy)]
struct Member {
    hwnd: HWND,
    outer: RECT,
    frame: RECT,
}

struct Drag {
    leader: HWND,
    // Leader first. Empty after detaching or resizing, until the drag ends.
    members: Vec<Member>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum DetachKey {
    Alt,
    Ctrl,
    Shift,
}

impl DetachKey {
    fn vk(self) -> VIRTUAL_KEY {
        match self {
            Self::Alt => VK_MENU,
            Self::Ctrl => VK_CONTROL,
            Self::Shift => VK_SHIFT,
        }
    }
}

// The drag leader chooses the modifier. Different peers can be open at once.
pub(crate) fn set_detach_key(window: &WebviewWindow, key: DetachKey) {
    if !window.label().starts_with("viewer-") {
        return;
    }
    let viewer = window.clone();
    let _ = window.run_on_main_thread(move || {
        let Ok(handle) = viewer.hwnd() else { return };
        let hwnd = HWND(handle.0);
        if VIEWERS.with_borrow(|live| live.contains(&hwnd)) {
            DETACH_KEYS.with_borrow_mut(|keys| {
                keys.retain(|(w, _)| *w != hwnd);
                keys.push((hwnd, key));
            });
        }
    });
}

fn detach_key(hwnd: HWND) -> VIRTUAL_KEY {
    DETACH_KEYS.with_borrow(|keys| {
        keys.iter()
            .find(|(w, _)| *w == hwnd)
            .map_or(VK_MENU, |(_, key)| key.vk())
    })
}

fn adjacent(a: RECT, b: RECT) -> bool {
    let vertical = a.bottom.min(b.bottom).saturating_sub(a.top.max(b.top));
    let horizontal = a.right.min(b.right).saturating_sub(a.left.max(b.left));
    (vertical >= 24 && (a.right.abs_diff(b.left) <= 2 || b.right.abs_diff(a.left) <= 2))
        || (horizontal >= 24 && (a.bottom.abs_diff(b.top) <= 2 || b.bottom.abs_diff(a.top) <= 2))
}

fn cluster(leader: Member, mut others: Vec<Member>) -> Vec<Member> {
    let mut group = vec![leader];
    let mut index = 0;
    while index < group.len() {
        let frame = group[index].frame;
        others.retain(|&candidate| {
            if adjacent(frame, candidate.frame) {
                group.push(candidate);
                false
            } else {
                true
            }
        });
        index += 1;
    }
    group
}

fn viewers() -> Vec<HWND> {
    VIEWERS.with_borrow(Clone::clone)
}

fn member(hwnd: HWND) -> Option<Member> {
    let mut outer = RECT::default();
    // SAFETY: The stack RECT lives through the query.
    unsafe { GetWindowRect(hwnd, &mut outer) }.ok()?;
    Some(Member {
        hwnd,
        outer,
        frame: visible_bounds(hwnd)?,
    })
}

fn should_snap(magnetic: bool, detaching: bool) -> bool {
    magnetic && !detaching
}

fn enabled(hwnd: HWND) -> bool {
    should_snap(
        MAGNETIC_SNAP.load(Ordering::Relaxed),
        unsafe { GetAsyncKeyState(i32::from(detach_key(hwnd).0)) } < 0,
    )
}

fn docked(leader: Option<Member>) -> Vec<Member> {
    if let Some(leader) = leader {
        let others = viewers()
            .into_iter()
            .filter(|&w| w != leader.hwnd)
            .filter_map(member)
            .collect();
        cluster(leader, others)
    } else {
        Vec::new()
    }
}

fn begin(hwnd: HWND) {
    let members = docked(member(hwnd).filter(|_| enabled(hwnd)));
    DRAG.with_borrow_mut(|drag| {
        *drag = Some(Drag {
            leader: hwnd,
            members,
        })
    });
}

fn detach(hwnd: HWND) {
    DRAG.with_borrow_mut(|drag| {
        if let Some(active) = drag.as_mut().filter(|d| d.leader == hwnd) {
            active.members.clear();
        }
    });
}

fn end(hwnd: HWND) {
    DRAG.with_borrow_mut(|drag| {
        if let Some(active) = drag {
            if active.leader == hwnd {
                *drag = None;
            } else {
                active.members.retain(|m| m.hwnd != hwnd);
            }
        }
    });
}

fn remember_normal(hwnd: HWND) {
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return;
    }
    let current = member(hwnd);
    LAST_NORMAL.with_borrow_mut(|cache| {
        cache.retain(|m| m.hwnd != hwnd);
        cache.extend(current);
    });
}

fn forget(hwnd: HWND) {
    DETACH_KEYS.with_borrow_mut(|keys| keys.retain(|(w, _)| *w != hwnd));
    LAST_NORMAL.with_borrow_mut(|cache| cache.retain(|m| m.hwnd != hwnd));
    MINIMIZED_GROUPS.with_borrow_mut(|groups| {
        groups.retain_mut(|g| {
            g.retain(|&w| w != hwnd);
            g.len() > 1
        });
    });
}

fn record_group(members: &[Member]) -> Vec<HWND> {
    if members.len() < 2 {
        return Vec::new();
    }
    let group: Vec<_> = members.iter().map(|m| m.hwnd).collect();
    MINIMIZED_GROUPS.with_borrow_mut(|groups| {
        groups.retain(|g| !g.iter().any(|w| group.contains(w)));
        groups.push(group.clone());
    });
    group
}

fn take_group(hwnd: HWND) -> Vec<HWND> {
    MINIMIZED_GROUPS.with_borrow_mut(|groups| {
        let Some(i) = groups.iter().position(|g| g.contains(&hwnd)) else {
            return Vec::new();
        };
        groups.swap_remove(i)
    })
}

fn sync_state(action: impl FnOnce()) {
    if !SYNCING_STATE.replace(true) {
        action();
        SYNCING_STATE.set(false);
    }
}

fn minimize_siblings(members: &[Member]) {
    let current = viewers();
    let live: Vec<_> = members
        .iter()
        .copied()
        .filter(|m| current.contains(&m.hwnd))
        .collect();
    for w in record_group(&live).into_iter().skip(1) {
        if VIEWERS.with_borrow(|v| v.contains(&w)) {
            let _ = unsafe { ShowWindow(w, SW_MINIMIZE) };
        }
    }
}

fn minimize_group(hwnd: HWND) {
    if !MAGNETIC_SNAP.load(Ordering::Relaxed) {
        return;
    }
    sync_state(|| {
        if MINIMIZED_GROUPS.with_borrow(|groups| groups.iter().any(|g| g.contains(&hwnd))) {
            return;
        }
        // Direct ShowWindow calls may deliver WM_SIZE without SC_MINIMIZE.
        let leader =
            LAST_NORMAL.with_borrow(|cache| cache.iter().find(|m| m.hwnd == hwnd).copied());
        minimize_siblings(&docked(leader));
    });
}

fn restore_or_raise(hwnd: HWND, active: bool) {
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return;
    }
    sync_state(|| {
        let group = take_group(hwnd);
        if !MAGNETIC_SNAP.load(Ordering::Relaxed) {
            return;
        }
        let restoring = !group.is_empty();
        for w in group {
            if w != hwnd
                && VIEWERS.with_borrow(|v| v.contains(&w))
                && unsafe { IsIconic(w) }.as_bool()
            {
                let _ = unsafe { ShowWindow(w, SW_SHOWNOACTIVATE) };
            }
        }
        if (active || restoring) && enabled(hwnd) {
            for m in docked(member(hwnd)).into_iter().skip(1) {
                if VIEWERS.with_borrow(|v| v.contains(&m.hwnd) && v.contains(&hwnd)) {
                    let _ = unsafe {
                        SetWindowPos(
                            m.hwnd,
                            hwnd,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        )
                    };
                }
            }
        }
    });
}

pub(super) fn install(window: &WebviewWindow) {
    // The async Tauri command runs off the window's owner thread.
    let viewer = window.clone();
    let result = window.run_on_main_thread(move || {
        let Ok(handle) = viewer.hwnd() else { return };
        let hwnd = HWND(handle.0);
        // SAFETY: The window belongs to this thread and no borrowed data is retained.
        if unsafe { SetWindowSubclass(hwnd, Some(subclass), SUBCLASS, 0) }.as_bool() {
            VIEWERS.with_borrow_mut(|windows| {
                if !windows.contains(&hwnd) {
                    windows.push(hwnd);
                }
            });
            remember_normal(hwnd);
        } else {
            tracing::warn!("Viewer snapping unavailable");
        }
    });
    if result.is_err() {
        tracing::warn!("Viewer snapping unavailable");
    }
}

unsafe extern "system" fn subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    match message {
        WM_SYSCOMMAND
            if wparam.0 as u32 & 0xfff0 == SC_MINIMIZE
                && !SYNCING_STATE.get()
                && MAGNETIC_SNAP.load(Ordering::Relaxed) =>
        {
            // Capture the entire cluster before DWM moves the leader offscreen.
            // Forward exactly once and respect cancellation by another subclass.
            let mut result = LRESULT::default();
            sync_state(|| {
                let members = docked(member(hwnd));
                result = DefSubclassProc(hwnd, message, wparam, lparam);
                if VIEWERS.with_borrow(|v| v.contains(&hwnd)) && IsIconic(hwnd).as_bool() {
                    minimize_siblings(&members);
                }
            });
            return result;
        }
        WM_WINDOWPOSCHANGED => remember_normal(hwnd),
        WM_SIZE if wparam.0 as u32 == SIZE_MINIMIZED => minimize_group(hwnd),
        WM_SIZE if wparam.0 as u32 == SIZE_RESTORED => restore_or_raise(hwnd, false),
        WM_ACTIVATE if matches!(wparam.0 as u32 & 0xffff, WA_ACTIVE | WA_CLICKACTIVE) => {
            restore_or_raise(hwnd, true);
        }
        WM_ENTERSIZEMOVE => begin(hwnd),
        WM_SIZING => detach(hwnd),
        WM_EXITSIZEMOVE => end(hwnd),
        WM_NCDESTROY => {
            end(hwnd);
            forget(hwnd);
            let _ = VIEWERS.try_with(|windows| windows.borrow_mut().retain(|&w| w != hwnd));
            let _ = RemoveWindowSubclass(hwnd, Some(subclass), id);
        }
        WM_WINDOWPOSCHANGING if !MOVING_GROUP.get() && !SYNCING_STATE.get() => {
            // SAFETY: This message supplies a writable WINDOWPOS for this call.
            if let Some(pos) = (lparam.0 as *mut WINDOWPOS).as_mut() {
                adjust(hwnd, pos);
            }
        }
        _ => {}
    }
    DefSubclassProc(hwnd, message, wparam, lparam)
}

fn visible_bounds(hwnd: HWND) -> Option<RECT> {
    let mut frame = RECT::default();
    let mut cloaked = 0u32;
    // SAFETY: DWM writes into stack values of the required type and size.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool()
        {
            return None;
        }
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            std::ptr::addr_of_mut!(cloaked).cast(),
            size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return None;
        }
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            std::ptr::addr_of_mut!(frame).cast(),
            size_of::<RECT>() as u32,
        )
        .ok()?;
    }
    (frame.left < frame.right && frame.top < frame.bottom).then_some(frame)
}

fn adjust(hwnd: HWND, pos: &mut WINDOWPOS) {
    if !enabled(hwnd) {
        detach(hwnd);
        return;
    }
    let Some(current) = member(hwnd) else { return };
    let outer = current.outer;
    // Avoid moving a resizing edge, a maximize request, or a DPI resize.
    if !pos.flags.contains(SWP_NOSIZE)
        && (pos.cx != outer.right.saturating_sub(outer.left)
            || pos.cy != outer.bottom.saturating_sub(outer.top))
    {
        detach(hwnd);
        return;
    }
    if pos.flags.contains(SWP_NOMOVE) {
        return;
    }
    // Snapshot first. Never keep a RefCell borrow across a reentrant Win32 call.
    let group = DRAG
        .with_borrow(|drag| {
            drag.as_ref()
                .filter(|d| d.leader == hwnd)
                .map(|d| d.members.clone())
        })
        .unwrap_or_else(|| vec![current]);
    if group.is_empty() {
        return;
    }
    let others: Vec<_> = viewers()
        .into_iter()
        .filter(|&w| !group.iter().any(|m| m.hwnd == w))
        .filter_map(visible_bounds)
        .collect();
    (pos.x, pos.y) = snap_group(&group, (pos.x, pos.y), &others);
    let moves: Vec<_> = followers(&group, (pos.x, pos.y))
        .filter(|&(w, _, _)| visible_bounds(w).is_some())
        .collect();
    if !moves.is_empty() {
        MOVING_GROUP.set(true);
        let result = move_together(&moves);
        MOVING_GROUP.set(false);
        if result.is_err() {
            detach(hwnd);
        }
    }
}

fn followers(group: &[Member], (x, y): (i32, i32)) -> impl Iterator<Item = (HWND, i32, i32)> + '_ {
    let origin = group[0].outer;
    let dx = x.saturating_sub(origin.left);
    let dy = y.saturating_sub(origin.top);
    group.iter().skip(1).map(move |m| {
        (
            m.hwnd,
            m.outer.left.saturating_add(dx),
            m.outer.top.saturating_add(dy),
        )
    })
}

fn move_together(moves: &[(HWND, i32, i32)]) -> windows::core::Result<()> {
    // SAFETY: All handles belong to this UI thread. A failed DeferWindowPos
    // invalidates the batch, so do not call EndDeferWindowPos on that path.
    unsafe {
        let mut batch = BeginDeferWindowPos(moves.len() as i32)?;
        for &(hwnd, x, y) in moves {
            batch = DeferWindowPos(
                batch,
                hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        EndDeferWindowPos(batch)
    }
}

// Compare visual edges in physical pixels, but apply the resulting delta to
// the proposed outer window origin. This preserves asymmetric resize borders.
fn snap_group(group: &[Member], (x, y): (i32, i32), others: &[RECT]) -> (i32, i32) {
    let outer = group[0].outer;
    let dx = x.saturating_sub(outer.left);
    let dy = y.saturating_sub(outer.top);
    let mut best_x = None;
    let mut best_y = None;
    for member in group {
        let frame = member.frame;
        let left = frame.left.saturating_add(dx);
        let right = frame.right.saturating_add(dx);
        let top = frame.top.saturating_add(dy);
        let bottom = frame.bottom.saturating_add(dy);
        for p in others {
            if top < p.bottom && bottom > p.top {
                consider(
                    &mut best_x,
                    [p.right.saturating_sub(left), p.left.saturating_sub(right)],
                    [p.top.saturating_sub(top), p.bottom.saturating_sub(bottom)],
                );
            }
            if left < p.right && right > p.left {
                consider(
                    &mut best_y,
                    [p.bottom.saturating_sub(top), p.top.saturating_sub(bottom)],
                    [p.left.saturating_sub(left), p.right.saturating_sub(right)],
                );
            }
        }
    }
    let shift_x = best_x
        .map(|m| m.0)
        .or_else(|| best_y.map(|m| m.1))
        .unwrap_or(0);
    let shift_y = best_y
        .map(|m| m.0)
        .or_else(|| best_x.map(|m| m.1))
        .unwrap_or(0);
    (x.saturating_add(shift_x), y.saturating_add(shift_y))
}

fn consider(best: &mut Option<(i32, i32)>, opposite: [i32; 2], parallel: [i32; 2]) {
    let near = |values: [i32; 2]| {
        values
            .into_iter()
            .filter(|n| n.saturating_abs() <= THRESHOLD)
            .min_by_key(|n| n.abs())
    };
    if let Some(delta) = near(opposite) {
        if best.is_none_or(|(old, _)| delta.abs() < old.abs()) {
            *best = Some((delta, near(parallel).unwrap_or(0)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(
        outer: RECT,
        frame: RECT,
        origin: (i32, i32),
        others: impl Iterator<Item = RECT>,
    ) -> (i32, i32) {
        snap_group(
            &[Member {
                hwnd: HWND::default(),
                outer,
                frame,
            }],
            origin,
            &others.collect::<Vec<_>>(),
        )
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    fn tile(id: usize, x: i32, y: i32) -> Member {
        Member {
            hwnd: HWND(id as *mut _),
            frame: rect(x, y, x + 100, y + 100),
            outer: rect(x - 7, y, x + 107, y + 107),
        }
    }

    #[test]
    fn detach_modifier_follows_each_leader_and_expires_with_its_hwnd() {
        let a = tile(1, 0, 0).hwnd;
        let b = tile(2, 100, 0).hwnd;
        assert_eq!(detach_key(a), VK_MENU);
        DETACH_KEYS
            .with_borrow_mut(|keys| keys.extend([(a, DetachKey::Ctrl), (b, DetachKey::Shift)]));
        assert_eq!(detach_key(a), VK_CONTROL);
        forget(a);
        assert_eq!(detach_key(a), VK_MENU);
        assert_eq!(detach_key(b), VK_SHIFT);
        forget(b);
    }

    #[test]
    fn pair_can_be_restored_once_from_either_member() {
        let a = tile(1, 0, 0);
        let b = tile(2, 100, 0);
        for w in [a.hwnd, b.hwnd] {
            let pair = record_group(&cluster(a, vec![b]));
            assert_eq!(pair, [a.hwnd, b.hwnd]);
            assert_eq!(take_group(w), pair);
            assert!(take_group(a.hwnd).is_empty());
        }
        assert!(record_group(&cluster(a, vec![tile(2, 104, 0)])).is_empty());
    }

    #[test]
    fn destroyed_members_leave_only_restorable_groups() {
        let a = tile(1, 0, 0);
        let b = tile(2, 100, 0);
        let c = tile(3, 200, 0);
        let chain = cluster(a, vec![c, b]);
        assert_eq!(record_group(&chain), [a.hwnd, b.hwnd, c.hwnd]);
        forget(b.hwnd);
        assert!(take_group(b.hwnd).is_empty());
        assert_eq!(take_group(c.hwnd), [a.hwnd, c.hwnd]);
        record_group(&chain);
        forget(a.hwnd);
        forget(c.hwnd);
        assert!(take_group(b.hwnd).is_empty());
    }

    #[test]
    fn state_guard_ignores_nested_notifications_and_resets() {
        sync_state(|| {
            sync_state(|| panic!("nested activation"));
            assert!(SYNCING_STATE.get());
        });
        assert!(!SYNCING_STATE.get());
    }

    #[test]
    fn docking_requires_two_pixel_edges_and_twenty_four_pixels_of_overlap() {
        let a = tile(1, 0, 0).frame;
        for (x, y, expected) in [
            (102, 76, true),
            (98, 76, true),
            (103, 76, false),
            (100, 77, false),
            (76, 102, true),
            (77, 100, false),
            (100, 100, false),
        ] {
            let b = tile(2, x, y).frame;
            assert_eq!(adjacent(a, b), expected);
            assert_eq!(adjacent(b, a), expected);
        }
    }

    #[test]
    fn horizontal_pair_moves_from_original_outer_positions_and_snaps_at_far_edge() {
        let a = tile(1, 0, 0);
        let b = tile(2, 100, 0);
        let outside = tile(3, 350, 0);
        let group = cluster(a, vec![outside, b]);
        assert_eq!(group.len(), 2);
        let pos = snap_group(&group, (135, 5), &[outside.frame]);
        assert_eq!(pos, (143, 0));
        assert_eq!(
            followers(&group, pos).collect::<Vec<_>>(),
            [(b.hwnd, 243, 0)]
        );
        assert_eq!(
            followers(&group, (-57, -33)).collect::<Vec<_>>(),
            [(b.hwnd, 43, -33)]
        );
    }

    #[test]
    fn l_chain_and_grid_move_each_member_once_and_leave_gaps_alone() {
        let a = tile(1, -100, 0);
        let b = tile(2, 0, 0);
        let c = tile(3, 0, 100);
        let d = tile(4, -100, 100);
        let separate = tile(5, 103, 0);
        let group = cluster(a, vec![c, separate, b]);
        assert_eq!(
            followers(&group, (-80, 30)).collect::<Vec<_>>(),
            [(b.hwnd, 20, 30), (c.hwnd, 20, 130)]
        );
        let grid = cluster(c, vec![a, b, d, separate]);
        assert_eq!(grid.len(), 4);
        assert_eq!(
            followers(&grid, (3, 95)).collect::<Vec<_>>(),
            [(b.hwnd, 3, -5), (d.hwnd, -97, 95), (a.hwnd, -97, -5)]
        );
    }

    #[test]
    fn alt_or_resize_detaches_until_exit_and_destroy_forgets_followers() {
        assert!(should_snap(true, false));
        assert!(!should_snap(true, true));
        assert!(!should_snap(false, false));
        let a = tile(1, 0, 0);
        let b = tile(2, 100, 0);
        DRAG.with_borrow_mut(|drag| {
            *drag = Some(Drag {
                leader: a.hwnd,
                members: vec![a, b],
            })
        });
        end(b.hwnd);
        DRAG.with_borrow(|drag| assert_eq!(drag.as_ref().unwrap().members.len(), 1));
        detach(a.hwnd);
        DRAG.with_borrow(|drag| assert!(drag.as_ref().unwrap().members.is_empty()));
        end(a.hwnd);
        DRAG.with_borrow(|drag| assert!(drag.is_none()));
    }

    #[test]
    fn all_four_sides_align_on_inclusive_threshold() {
        let frame = rect(0, 0, 100, 100);
        let at = |x, y| snap(frame, frame, (x, y), [frame].into_iter());
        assert_eq!(at(-116, -16), (-100, 0));
        assert_eq!(at(84, 16), (100, 0));
        assert_eq!(at(16, -84), (0, -100));
        assert_eq!(at(-16, 116), (0, 100));
        assert_eq!(at(117, 1), (117, 1));
        assert_eq!(at(105, 17), (100, 17));
        assert_eq!(at(105, 230), (105, 230));
    }

    #[test]
    fn invisible_borders_and_negative_coordinates() {
        let outer = rect(-7, 0, 107, 107);
        let frame = rect(0, 0, 100, 100);
        let left = rect(-300, -100, -200, 50);
        assert_eq!(
            snap(outer, frame, (-211, -56), [left].into_iter()),
            (-207, -50)
        );
        assert_eq!(
            snap(outer, frame, (-300, 65), [left].into_iter()),
            (-307, 50)
        );
    }

    #[test]
    fn nearest_edges_win_on_both_axes() {
        let frame = rect(0, 0, 100, 100);
        let peers = [
            rect(-112, 0, -12, 100),
            rect(-102, 0, -2, 100),
            rect(0, 103, 100, 203),
        ];
        assert_eq!(snap(frame, frame, (0, 0), peers.into_iter()), (-2, 3));
    }
}
