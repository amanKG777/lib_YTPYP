//! Safe wrapper around the embedded QuickJS engine (see `csrc/js_shim.c`).
//! Scripts run sandboxed: no file, network or OS access.

use std::marker::PhantomData;
use std::os::raw::{c_char, c_int, c_uint};
use std::time::Duration;

/// Stack the calling thread must have. The solver recurses deeply over the player's syntax tree.
pub const THREAD_STACK: usize = 32 << 20;
const JS_STACK: usize = 24 << 20;
const MEMORY_LIMIT: usize = 1 << 30;

#[repr(C)]
struct RawEngine {
    _private: [u8; 0],
}

extern "C" {
    fn ytjs_new(stack_size: usize, memory_limit: usize) -> *mut RawEngine;
    fn ytjs_free(e: *mut RawEngine);
    fn ytjs_run(
        e: *mut RawEngine,
        code: *const c_char,
        code_len: usize,
        input: *const c_char,
        input_len: usize,
        timeout_ms: c_uint,
        out_len: *mut usize,
        ok: *mut c_int,
    ) -> *mut c_char;
    fn ytjs_free_text(p: *mut c_char);
}

/// A JavaScript engine. Not `Send`: QuickJS measures its stack from the creating thread, which
/// must have been started with at least `THREAD_STACK` bytes.
pub struct Engine {
    raw: *mut RawEngine,
    _not_send: PhantomData<*mut ()>,
}

impl Engine {
    pub fn new() -> Result<Self, String> {
        let raw = unsafe { ytjs_new(JS_STACK, MEMORY_LIMIT) };
        if raw.is_null() {
            return Err("Could not start the JavaScript engine".to_string());
        }
        Ok(Engine { raw, _not_send: PhantomData })
    }

    /// Evaluates `code` and returns the result as text.
    pub fn eval(&self, code: &str, timeout: Duration) -> Result<String, String> {
        self.run(code, None, timeout)
    }

    /// Evaluates `code`, which must yield a function, and calls that with `input`.
    pub fn call(&self, code: &str, input: &str, timeout: Duration) -> Result<String, String> {
        self.run(code, Some(input), timeout)
    }

    fn run(&self, code: &str, input: Option<&str>, timeout: Duration) -> Result<String, String> {
        // QuickJS requires the source to be NUL-terminated.
        let mut source = Vec::with_capacity(code.len() + 1);
        source.extend_from_slice(code.as_bytes());
        source.push(0);
        let (input_ptr, input_len) = input.map_or((std::ptr::null(), 0), |s| (s.as_ptr().cast(), s.len()));
        let mut len = 0usize;
        let mut ok = 0;
        let text = unsafe {
            let p = ytjs_run(
                self.raw,
                source.as_ptr().cast(),
                code.len(),
                input_ptr,
                input_len,
                timeout.as_millis().min(c_uint::MAX as u128) as c_uint,
                &mut len,
                &mut ok,
            );
            if p.is_null() {
                return Err("JavaScript engine ran out of memory".to_string());
            }
            let s = String::from_utf8_lossy(std::slice::from_raw_parts(p.cast::<u8>(), len)).into_owned();
            ytjs_free_text(p);
            s
        };
        if ok != 0 { Ok(text) } else { Err(text) }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        unsafe { ytjs_free(self.raw) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Duration = Duration::from_secs(5);

    fn on_big_stack(f: fn()) {
        std::thread::Builder::new().stack_size(THREAD_STACK).spawn(f).unwrap().join().unwrap();
    }

    #[test]
    fn runs_code_and_keeps_state() {
        on_big_stack(|| {
            let e = Engine::new().unwrap();
            e.eval("var k = 6; 0", T).unwrap();
            assert_eq!(e.call("(function (s) { return s + k * 7 })", "é=", T).unwrap(), "é=42");
            assert!(e.eval("throw new Error('boom')", T).unwrap_err().contains("boom"));
            assert_eq!(e.eval("k", T).unwrap(), "6");
        });
    }

    #[test]
    fn stops_runaway_code_and_recursion() {
        on_big_stack(|| {
            let e = Engine::new().unwrap();
            assert!(e.eval("for (;;) {}", Duration::from_millis(100)).is_err());
            assert!(e.eval("(function f() { return f() + 1 })()", T).is_err());
            assert_eq!(e.eval("1 + 1", T).unwrap(), "2");
        });
    }

    #[test]
    fn has_no_host_access() {
        on_big_stack(|| {
            let e = Engine::new().unwrap();
            assert_eq!(e.eval("[typeof std, typeof os, typeof require, typeof fetch].join()", T).unwrap(),
                "undefined,undefined,undefined,undefined");
        });
    }
}
