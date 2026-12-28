//! Safe wrappers over the Blood cdylib (`blood/hyperemia`).
//!
//! Blood owns easing, effect ids, hexagonal math and the explicit state
//! machine transitions. This module is the only place that touches the C ABI.

use std::sync::Once;

pub const MODE_IDLE: u32 = 0;
pub const MODE_TRANSITIONING: u32 = 1;
pub const EVENT_SET_IMAGE: u32 = 0;
pub const EVENT_TICK_FINISHED: u32 = 1;
pub const EVENT_PAUSE: u32 = 2;
pub const EVENT_RESUME: u32 = 3;

extern "C" {
    fn blood_thread_enter() -> i32;
    fn hyperemia_eased_progress(elapsed_ms: u64, duration_ms: u64) -> f32;
    fn hyperemia_effect_id_from_name(name_ptr: *const u8, name_len: usize) -> i32;
    #[cfg(test)]
    fn hyperemia_effect_count() -> u32;
    #[cfg(test)]
    fn hyperemia_hex_threshold(q: i64, r: i64, rings: u64) -> f32;
    fn hyperemia_next_mode(mode: u32, event: u32) -> u32;
    fn hyperemia_next_pause_count(count: u64, event: u32) -> u64;
    fn hyperemia_should_render(mode: u32, pause_count: u64) -> bool;
    fn hyperemia_next_index(current: u64, count: u64) -> u64;
    fn hyperemia_prev_index(current: u64, count: u64) -> u64;
}

static ENTERED: Once = Once::new();

fn enter() {
    ENTERED.call_once(|| {
        // SAFETY: blood_thread_enter registers this thread with the Blood
        // runtime; called exactly once per process via Once.
        let code = unsafe { blood_thread_enter() };
        assert_eq!(code, 0, "blood_thread_enter failed with {code}");
    });
}

pub fn eased_progress(elapsed_ms: u64, duration_ms: u64) -> f32 {
    enter();
    // SAFETY: scalar arguments only, no pointers cross the boundary.
    unsafe { hyperemia_eased_progress(elapsed_ms, duration_ms) }
}

pub fn effect_id_from_name(name: &str) -> Option<u32> {
    enter();
    // SAFETY: name_ptr/name_len describe the live `name` bytes for the call.
    let id = unsafe { hyperemia_effect_id_from_name(name.as_ptr(), name.len()) };
    if id < 0 { None } else { Some(id as u32) }
}

#[cfg(test)]
pub fn effect_count() -> u32 {
    enter();
    // SAFETY: no arguments.
    unsafe { hyperemia_effect_count() }
}

#[cfg(test)]
pub fn hex_threshold(q: i64, r: i64, rings: u64) -> f32 {
    enter();
    // SAFETY: scalar arguments only.
    unsafe { hyperemia_hex_threshold(q, r, rings) }
}

pub fn next_mode(mode: u32, event: u32) -> u32 {
    enter();
    // SAFETY: scalar arguments only.
    unsafe { hyperemia_next_mode(mode, event) }
}

pub fn next_pause_count(count: u64, event: u32) -> u64 {
    enter();
    // SAFETY: scalar arguments only.
    unsafe { hyperemia_next_pause_count(count, event) }
}

pub fn should_render(mode: u32, pause_count: u64) -> bool {
    enter();
    // SAFETY: scalar arguments only.
    unsafe { hyperemia_should_render(mode, pause_count) }
}

pub fn next_index(current: u64, count: u64) -> u64 {
    enter();
    // SAFETY: scalar arguments only.
    unsafe { hyperemia_next_index(current, count) }
}

pub fn prev_index(current: u64, count: u64) -> u64 {
    enter();
    // SAFETY: scalar arguments only.
    unsafe { hyperemia_prev_index(current, count) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effect_names_map_to_blood_ids() {
        assert_eq!(effect_id_from_name("fade"), Some(0));
        assert_eq!(effect_id_from_name("honeycomb"), Some(6));
        assert_eq!(effect_id_from_name("none"), Some(7));
        assert_eq!(effect_id_from_name("simple"), Some(8));
        assert_eq!(effect_id_from_name("outer"), Some(9));
        assert_eq!(effect_id_from_name("random"), None);
        assert_eq!(effect_id_from_name("zoom"), None);
        assert_eq!(effect_count(), 10);
    }

    #[test]
    fn easing_and_hex_and_state_come_from_blood() {
        assert_eq!(eased_progress(0, 2000), 0.0);
        assert_eq!(eased_progress(2000, 2000), 1.0);
        assert!(eased_progress(1000, 2000) > 0.5);
        assert_eq!(hex_threshold(0, 0, 4), 0.0);
        assert_eq!(hex_threshold(2, 0, 4), 0.5);
        assert_eq!(next_mode(MODE_IDLE, EVENT_SET_IMAGE), MODE_TRANSITIONING);
        assert_eq!(next_mode(MODE_TRANSITIONING, EVENT_TICK_FINISHED), MODE_IDLE);
        assert_eq!(next_pause_count(0, EVENT_PAUSE), 1);
        assert_eq!(next_pause_count(1, EVENT_RESUME), 0);
        assert!(should_render(MODE_TRANSITIONING, 0));
        assert!(!should_render(MODE_TRANSITIONING, 1));
        assert_eq!(next_index(2, 3), 0);
        assert_eq!(prev_index(0, 3), 2);
    }
}
