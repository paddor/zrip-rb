use std::ffi::{c_char, c_long, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

use rb_sys::{rb_data_type_t, size_t, VALUE};

pub type RbResult<T = VALUE> = Result<T, RubyErr>;

#[cfg(ruby_engine = "mri")]
type RbWithoutGvlFunc = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
#[cfg(ruby_engine = "mri")]
type RbUnblockFunc = unsafe extern "C" fn(*mut c_void);

#[cfg(ruby_engine = "mri")]
unsafe extern "C" {
    fn rb_thread_call_without_gvl(
        func: Option<RbWithoutGvlFunc>,
        data1: *mut c_void,
        ubf: Option<RbUnblockFunc>,
        data2: *mut c_void,
    ) -> *mut c_void;
}

#[derive(Debug)]
pub enum RubyErr {
    Jump(i32),
    Error { class: VALUE, message: String },
}

impl RubyErr {
    pub fn new(class: VALUE, message: impl Into<String>) -> Self {
        Self::Error {
            class,
            message: message.into(),
        }
    }

    pub fn arg(message: impl Into<String>) -> Self {
        Self::new(unsafe { rb_sys::rb_eArgError }, message)
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::new(unsafe { rb_sys::rb_eRuntimeError }, message)
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new(unsafe { rb_sys::rb_eTypeError }, message)
    }
}

pub fn wrap<F>(f: F) -> VALUE
where
    F: FnOnce() -> RbResult<VALUE>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => raise(err),
        Err(_) => raise(RubyErr::runtime("native Rust panic")),
    }
}

pub fn wrap_init<F>(f: F)
where
    F: FnOnce() -> RbResult<()>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => raise(err),
        Err(_) => raise(RubyErr::runtime("native Rust panic")),
    }
}

pub fn raise(err: RubyErr) -> ! {
    match err {
        // Preserve Ruby's tag and pending error info for Thread#kill and
        // catch/throw, as well as ordinary exceptions.
        RubyErr::Jump(state) => unsafe { rb_sys::rb_jump_tag(state) },
        RubyErr::Error { class, message } => {
            let exc = error_exception(class, message);
            unsafe { rb_sys::rb_exc_raise(exc) }
        }
    }
}

fn error_exception(class: VALUE, message: String) -> VALUE {
    let message = message.replace('\0', "\\0");
    let c_message = CString::new(message).unwrap_or_else(|_| CString::new("Ruby error").unwrap());
    unsafe { rb_sys::rb_exc_new_cstr(class, c_message.as_ptr()) }
}

struct ProtectData<F> {
    func: Option<F>,
    panicked: bool,
}

pub fn protect_value<F>(func: F) -> RbResult<VALUE>
where
    F: FnOnce() -> VALUE,
{
    unsafe extern "C" fn call<F>(arg: VALUE) -> VALUE
    where
        F: FnOnce() -> VALUE,
    {
        let data = unsafe { &mut *(arg as *mut ProtectData<F>) };
        let Some(func) = data.func.take() else {
            data.panicked = true;
            return qnil();
        };

        match catch_unwind(AssertUnwindSafe(func)) {
            Ok(value) => value,
            Err(_) => {
                data.panicked = true;
                qnil()
            }
        }
    }

    let mut data = ProtectData {
        func: Some(func),
        panicked: false,
    };
    let mut state = 0;
    let value = unsafe {
        rb_sys::rb_protect(
            Some(call::<F>),
            &mut data as *mut ProtectData<F> as VALUE,
            &mut state,
        )
    };

    if state != 0 {
        Err(RubyErr::Jump(state))
    } else if data.panicked {
        Err(RubyErr::runtime("native Rust panic"))
    } else {
        Ok(value)
    }
}

pub fn protect_unit<F>(func: F) -> RbResult<()>
where
    F: FnOnce(),
{
    protect_value(|| {
        func();
        qnil()
    })?;
    Ok(())
}

#[cfg(ruby_engine = "mri")]
struct WithoutGvlData<F, R> {
    func: Option<F>,
    output: Option<std::thread::Result<R>>,
}

#[cfg(ruby_engine = "mri")]
unsafe extern "C" fn without_gvl_trampoline<F, R>(data: *mut c_void) -> *mut c_void
where
    F: FnOnce() -> R,
{
    let data = unsafe { &mut *(data.cast::<WithoutGvlData<F, R>>()) };
    // Rust panics must be caught before returning through the C callback.
    data.output = Some(catch_unwind(AssertUnwindSafe(|| {
        data.func.take().expect("missing without-GVL function")()
    })));
    ptr::null_mut()
}

#[cfg(ruby_engine = "mri")]
fn without_gvl<F, R>(func: F) -> RbResult<R>
where
    F: FnOnce() -> R,
{
    let mut data = WithoutGvlData {
        func: Some(func),
        output: None,
    };
    // Ruby checks interrupts before and after the callback. Protect the call
    // so an exception still drops native output and borrowed strings.
    protect_unit(|| unsafe {
        rb_thread_call_without_gvl(
            Some(without_gvl_trampoline::<F, R>),
            (&mut data as *mut WithoutGvlData<F, R>).cast::<c_void>(),
            None,
            ptr::null_mut(),
        );
    })?;
    data.output
        .ok_or_else(|| RubyErr::runtime("without-GVL callback did not run"))?
        .map_err(|_| RubyErr::runtime("native Rust panic"))
}

#[cfg(ruby_engine = "mri")]
pub fn maybe_without_gvl<F, R>(release_gvl: bool, func: F) -> RbResult<R>
where
    F: FnOnce() -> R,
{
    if release_gvl {
        without_gvl(func)
    } else {
        Ok(func())
    }
}

#[cfg(not(ruby_engine = "mri"))]
pub fn maybe_without_gvl<F, R>(_release_gvl: bool, func: F) -> RbResult<R>
where
    F: FnOnce() -> R,
{
    Ok(func())
}

pub const fn qnil() -> VALUE {
    rb_sys::ruby_special_consts::RUBY_Qnil as VALUE
}

pub const fn qtrue() -> VALUE {
    rb_sys::ruby_special_consts::RUBY_Qtrue as VALUE
}

pub const fn qfalse() -> VALUE {
    rb_sys::ruby_special_consts::RUBY_Qfalse as VALUE
}

pub fn bool_value(value: bool) -> VALUE {
    if value {
        qtrue()
    } else {
        qfalse()
    }
}

pub fn new_binary_string(bytes: &[u8]) -> RbResult<VALUE> {
    let len = c_long_len(bytes.len())?;
    let ptr = if bytes.is_empty() {
        ptr::null()
    } else {
        bytes.as_ptr() as *const c_char
    };
    protect_value(|| unsafe { rb_sys::rb_str_new(ptr, len) })
}

pub fn string_value(value: VALUE) -> RbResult<VALUE> {
    protect_value(|| unsafe { rb_sys::rb_str_to_str(value) })
}

pub fn frozen_shareable_flags() -> VALUE {
    #[cfg(ruby_engine = "mri")]
    {
        // RUBY_TYPED_FROZEN_SHAREABLE equals RUBY_FL_SHAREABLE in Ruby headers.
        1 | rb_sys::ruby_fl_type::RUBY_FL_SHAREABLE as VALUE
    }
    #[cfg(not(ruby_engine = "mri"))]
    {
        1
    }
}

/// A typed data type without references to other objects. All other fields
/// stay zero, whichever this Ruby has: 4.1 added some.
pub fn data_type(
    name: *const c_char,
    free: unsafe extern "C" fn(*mut c_void),
    size: unsafe extern "C" fn(*const c_void) -> size_t,
    flags: VALUE,
) -> rb_data_type_t {
    let mut data_type: rb_data_type_t = unsafe { std::mem::zeroed() };

    data_type.wrap_struct_name = name;
    data_type.function.dfree = Some(free);
    data_type.function.dsize = Some(size);
    data_type.flags = flags;

    data_type
}

pub fn make_shareable(value: VALUE) -> RbResult<()> {
    protect_unit(|| unsafe { rb_sys::RB_OBJ_FREEZE(value) })?;
    #[cfg(ruby_engine = "mri")]
    protect_value(|| unsafe { rb_sys::rb_ractor_make_shareable(value) })?;
    Ok(())
}

pub fn value_to_bytes(value: VALUE) -> RbResult<Vec<u8>> {
    let string = string_value(value)?;
    bytes_from_string_value(string).map(|bytes| bytes.to_vec())
}

pub fn value_to_option_usize(value: VALUE) -> RbResult<Option<usize>> {
    if value == qnil() {
        Ok(None)
    } else {
        value_to_usize(value).map(Some)
    }
}

pub fn value_to_option_bytes(value: VALUE) -> RbResult<Option<Vec<u8>>> {
    if value == qnil() {
        Ok(None)
    } else {
        value_to_bytes(value).map(Some)
    }
}

pub enum InputBytes {
    #[cfg(ruby_engine = "mri")]
    Borrowed(BorrowedStringBytes),
    #[cfg(not(ruby_engine = "mri"))]
    Owned(Vec<u8>),
}

impl InputBytes {
    pub fn as_slice(&self) -> &[u8] {
        match self {
            #[cfg(ruby_engine = "mri")]
            Self::Borrowed(bytes) => bytes.as_slice(),
            #[cfg(not(ruby_engine = "mri"))]
            Self::Owned(bytes) => bytes.as_slice(),
        }
    }

    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn freeze_for_without_gvl(&mut self, release_gvl: bool) -> RbResult<()> {
        if !release_gvl {
            return Ok(());
        }

        match self {
            #[cfg(ruby_engine = "mri")]
            Self::Borrowed(bytes) => bytes.freeze(),
            #[cfg(not(ruby_engine = "mri"))]
            Self::Owned(_) => Ok(()),
        }
    }
}

#[cfg(ruby_engine = "mri")]
pub struct BorrowedStringBytes {
    value: VALUE,
    ptr: *const u8,
    len: usize,
    frozen: bool,
}

#[cfg(ruby_engine = "mri")]
impl BorrowedStringBytes {
    fn new(value: VALUE) -> RbResult<Self> {
        let string = string_value(value)?;
        let bytes = bytes_from_string_value(string)?;
        Ok(Self {
            value: string,
            ptr: bytes.as_ptr(),
            len: bytes.len(),
            frozen: false,
        })
    }

    fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }

    // Borrow from a frozen copy before releasing the GVL. The copy shares the
    // heap buffer, and a write to the caller's String copies that buffer first,
    // so other threads may mutate or borrow the caller's String meanwhile.
    fn freeze(&mut self) -> RbResult<()> {
        if self.frozen {
            return Ok(());
        }

        let frozen = protect_value(|| unsafe { rb_sys::rb_str_new_frozen(self.value) })?;
        let bytes = bytes_from_string_value(frozen)?;
        self.value = frozen;
        self.ptr = bytes.as_ptr();
        self.len = bytes.len();
        self.frozen = true;
        Ok(())
    }
}

#[cfg(ruby_engine = "mri")]
impl Drop for BorrowedStringBytes {
    fn drop(&mut self) {
        let _ = rb_sys::rb_gc_guard!(self.value);
    }
}

pub fn input_bytes(value: VALUE) -> RbResult<InputBytes> {
    #[cfg(ruby_engine = "mri")]
    {
        BorrowedStringBytes::new(value).map(InputBytes::Borrowed)
    }

    #[cfg(not(ruby_engine = "mri"))]
    {
        value_to_bytes(value).map(InputBytes::Owned)
    }
}

fn bytes_from_string_value(string: VALUE) -> RbResult<&'static [u8]> {
    let len = unsafe { rb_sys::RSTRING_LEN(string) };
    if len < 0 {
        return Err(RubyErr::runtime("negative String length"));
    }
    if len == 0 {
        return Ok(&[]);
    }

    let ptr = unsafe { rb_sys::RSTRING_PTR(string) };
    if ptr.is_null() {
        return Err(RubyErr::runtime("null String pointer"));
    }

    Ok(unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) })
}

pub fn value_to_usize(value: VALUE) -> RbResult<usize> {
    let mut out = 0i64;
    protect_value(|| {
        out = unsafe { rb_sys::rb_num2long(value) as i64 };
        qnil()
    })?;
    usize::try_from(out).map_err(|_| RubyErr::arg("integer must be non-negative"))
}

pub fn value_to_u32(value: VALUE) -> RbResult<u32> {
    u32::try_from(value_to_usize(value)?).map_err(|_| RubyErr::arg("integer too large"))
}

#[allow(dead_code)]
pub fn value_to_i32(value: VALUE) -> RbResult<i32> {
    let mut out = 0i64;
    protect_value(|| {
        out = unsafe { rb_sys::rb_num2long(value) as i64 };
        qnil()
    })?;
    i32::try_from(out).map_err(|_| RubyErr::arg("integer too large"))
}

pub fn value_to_u64(value: VALUE) -> RbResult<u64> {
    Ok(value_to_usize(value)? as u64)
}

pub fn u64_value(value: u64) -> RbResult<VALUE> {
    protect_value(|| unsafe { rb_sys::rb_ull2inum(value) })
}

pub fn new_array(values: &[VALUE]) -> RbResult<VALUE> {
    protect_value(|| unsafe { rb_sys::rb_ary_new_from_values(values.len() as _, values.as_ptr()) })
}

pub fn usize_value(value: usize) -> RbResult<VALUE> {
    protect_value(|| unsafe { rb_sys::rb_ull2inum(value as u64) })
}

#[allow(dead_code)]
pub fn i32_value(value: i32) -> VALUE {
    unsafe { rb_sys::rb_int2inum(value as isize) }
}

#[allow(dead_code)]
pub fn u64_option_value(value: Option<u64>) -> RbResult<VALUE> {
    match value {
        Some(value) => protect_value(|| unsafe { rb_sys::rb_ull2inum(value) }),
        None => Ok(qnil()),
    }
}

pub fn u32_option_value(value: Option<u32>) -> RbResult<VALUE> {
    match value {
        Some(value) => usize_value(value as usize),
        None => Ok(qnil()),
    }
}

pub unsafe fn wrap_typed_data<T>(
    class: VALUE,
    value: Box<T>,
    data_type: *const rb_data_type_t,
) -> RbResult<VALUE> {
    let raw = Box::into_raw(value);
    match protect_value(|| unsafe {
        rb_sys::rb_data_typed_object_wrap(class, raw as *mut c_void, data_type)
    }) {
        Ok(value) => Ok(value),
        Err(err) => {
            unsafe { drop(Box::from_raw(raw)) };
            Err(err)
        }
    }
}

pub unsafe fn typed_data_ref<T>(
    value: VALUE,
    data_type: *const rb_data_type_t,
    type_name: &str,
) -> RbResult<&'static T> {
    let mut ptr = std::ptr::null_mut();
    protect_unit(|| unsafe {
        ptr = rb_sys::rb_check_typeddata(value, data_type);
    })
    .map_err(|_| RubyErr::type_error(format!("expected {type_name}")))?;
    if ptr.is_null() {
        return Err(RubyErr::runtime(format!(
            "{type_name} data pointer is null"
        )));
    }

    Ok(unsafe { &*(ptr as *const T) })
}

pub unsafe fn define_module(name: &CStr) -> RbResult<VALUE> {
    protect_value(|| unsafe { rb_sys::rb_define_module(name.as_ptr()) })
}

pub unsafe fn define_class_under(outer: VALUE, name: &CStr, superclass: VALUE) -> RbResult<VALUE> {
    protect_value(|| unsafe { rb_sys::rb_define_class_under(outer, name.as_ptr(), superclass) })
}

pub unsafe fn define_error_under(outer: VALUE, name: &CStr, superclass: VALUE) -> RbResult<VALUE> {
    unsafe { define_class_under(outer, name, superclass) }
}

pub unsafe fn undef_alloc_func(class: VALUE) -> RbResult<()> {
    protect_unit(|| unsafe { rb_sys::rb_undef_alloc_func(class) })
}

#[allow(dead_code)]
pub unsafe fn define_module_function_0(
    module: VALUE,
    name: &CStr,
    func: unsafe extern "C" fn(VALUE) -> VALUE,
) -> RbResult<()> {
    protect_unit(|| unsafe {
        rb_sys::rb_define_module_function(module, name.as_ptr(), Some(transmute_0(func)), 0)
    })
}

#[allow(dead_code)]
pub unsafe fn define_module_function_1(
    module: VALUE,
    name: &CStr,
    func: unsafe extern "C" fn(VALUE, VALUE) -> VALUE,
) -> RbResult<()> {
    protect_unit(|| unsafe {
        rb_sys::rb_define_module_function(module, name.as_ptr(), Some(transmute_1(func)), 1)
    })
}

pub unsafe fn define_singleton_method_1(
    object: VALUE,
    name: &CStr,
    func: unsafe extern "C" fn(VALUE, VALUE) -> VALUE,
) -> RbResult<()> {
    protect_unit(|| unsafe {
        rb_sys::rb_define_singleton_method(object, name.as_ptr(), Some(transmute_1(func)), 1)
    })
}

#[allow(dead_code)]
pub unsafe fn define_singleton_method_2(
    object: VALUE,
    name: &CStr,
    func: unsafe extern "C" fn(VALUE, VALUE, VALUE) -> VALUE,
) -> RbResult<()> {
    protect_unit(|| unsafe {
        rb_sys::rb_define_singleton_method(object, name.as_ptr(), Some(transmute_2(func)), 2)
    })
}

#[allow(dead_code)]
pub unsafe fn define_singleton_method_3(
    object: VALUE,
    name: &CStr,
    func: unsafe extern "C" fn(VALUE, VALUE, VALUE, VALUE) -> VALUE,
) -> RbResult<()> {
    protect_unit(|| unsafe {
        rb_sys::rb_define_singleton_method(object, name.as_ptr(), Some(transmute_3(func)), 3)
    })
}

pub unsafe fn define_method_0(
    class: VALUE,
    name: &CStr,
    func: unsafe extern "C" fn(VALUE) -> VALUE,
) -> RbResult<()> {
    protect_unit(|| unsafe {
        rb_sys::rb_define_method(class, name.as_ptr(), Some(transmute_0(func)), 0)
    })
}

pub unsafe fn define_method_1(
    class: VALUE,
    name: &CStr,
    func: unsafe extern "C" fn(VALUE, VALUE) -> VALUE,
) -> RbResult<()> {
    protect_unit(|| unsafe {
        rb_sys::rb_define_method(class, name.as_ptr(), Some(transmute_1(func)), 1)
    })
}

pub unsafe fn define_method_2(
    class: VALUE,
    name: &CStr,
    func: unsafe extern "C" fn(VALUE, VALUE, VALUE) -> VALUE,
) -> RbResult<()> {
    protect_unit(|| unsafe {
        rb_sys::rb_define_method(class, name.as_ptr(), Some(transmute_2(func)), 2)
    })
}

pub unsafe fn define_method_4(
    class: VALUE,
    name: &CStr,
    func: unsafe extern "C" fn(VALUE, VALUE, VALUE, VALUE, VALUE) -> VALUE,
) -> RbResult<()> {
    protect_unit(|| unsafe {
        rb_sys::rb_define_method(class, name.as_ptr(), Some(transmute_4(func)), 4)
    })
}

unsafe fn transmute_4(
    func: unsafe extern "C" fn(VALUE, VALUE, VALUE, VALUE, VALUE) -> VALUE,
) -> unsafe extern "C" fn() -> VALUE {
    unsafe {
        std::mem::transmute::<
            unsafe extern "C" fn(VALUE, VALUE, VALUE, VALUE, VALUE) -> VALUE,
            unsafe extern "C" fn() -> VALUE,
        >(func)
    }
}

unsafe fn transmute_0(
    func: unsafe extern "C" fn(VALUE) -> VALUE,
) -> unsafe extern "C" fn() -> VALUE {
    unsafe {
        std::mem::transmute::<unsafe extern "C" fn(VALUE) -> VALUE, unsafe extern "C" fn() -> VALUE>(
            func,
        )
    }
}

unsafe fn transmute_1(
    func: unsafe extern "C" fn(VALUE, VALUE) -> VALUE,
) -> unsafe extern "C" fn() -> VALUE {
    unsafe {
        std::mem::transmute::<
            unsafe extern "C" fn(VALUE, VALUE) -> VALUE,
            unsafe extern "C" fn() -> VALUE,
        >(func)
    }
}

unsafe fn transmute_2(
    func: unsafe extern "C" fn(VALUE, VALUE, VALUE) -> VALUE,
) -> unsafe extern "C" fn() -> VALUE {
    unsafe {
        std::mem::transmute::<
            unsafe extern "C" fn(VALUE, VALUE, VALUE) -> VALUE,
            unsafe extern "C" fn() -> VALUE,
        >(func)
    }
}

#[allow(dead_code)]
unsafe fn transmute_3(
    func: unsafe extern "C" fn(VALUE, VALUE, VALUE, VALUE) -> VALUE,
) -> unsafe extern "C" fn() -> VALUE {
    unsafe {
        std::mem::transmute::<
            unsafe extern "C" fn(VALUE, VALUE, VALUE, VALUE) -> VALUE,
            unsafe extern "C" fn() -> VALUE,
        >(func)
    }
}

fn c_long_len(len: usize) -> RbResult<c_long> {
    c_long::try_from(len).map_err(|_| RubyErr::arg("length too large"))
}

#[cfg(all(test, ruby_engine = "mri"))]
mod tests {
    use super::*;

    fn run_callback<F, R>(func: F) -> std::thread::Result<R>
    where
        F: FnOnce() -> R,
    {
        let mut data = WithoutGvlData {
            func: Some(func),
            output: None,
        };
        unsafe {
            without_gvl_trampoline::<F, R>(
                (&mut data as *mut WithoutGvlData<F, R>).cast::<c_void>(),
            );
        }
        data.output.unwrap()
    }

    #[test]
    fn callback_catches_panics_before_returning_to_c() {
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct OnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let captured = OnDrop(dropped.clone());
        let result = run_callback(move || {
            let _captured = captured;
            panic!("callback panic");
        });
        assert!(result.is_err());
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }
}
