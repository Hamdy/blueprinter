//! Constants, interned names, and small helpers over the Ruby C API.

use rb_sys::*;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::ptr::addr_of_mut;

pub const NIL: VALUE = Qnil as VALUE;
pub const QTRUE: VALUE = Qtrue as VALUE;
pub const QFALSE: VALUE = Qfalse as VALUE;
pub const UNDEF: VALUE = Qundef as VALUE;
pub const PASS_KEYWORDS: c_int = 1;

macro_rules! globals {
    (ids { $($id:ident = $id_name:literal,)* } syms { $($sym:ident = $sym_name:literal,)* }
     consts { $($konst:ident = $path:literal,)* } $($extra:ident,)*) => {
        pub struct Globals {
            $(pub $id: ID,)* $(pub $sym: VALUE,)* $(pub $konst: VALUE,)* $(pub $extra: VALUE,)*
        }

        static mut GLOBALS: Globals = Globals {
            $($id: 0,)* $($sym: 0,)* $($konst: 0,)* $($extra: 0,)*
        };

        pub unsafe fn init_globals() -> &'static mut Globals {
            let g = &mut *addr_of_mut!(GLOBALS);
            $(g.$id = intern($id_name);)*
            $(g.$sym = rb_id2sym(intern($sym_name));)*
            $(
                g.$konst = rb_path2class($path.as_ptr());
                rb_gc_register_mark_object(g.$konst);
            )*
            g
        }
    };
}

globals! {
    ids {
        as_json = c"as_json",
        call = c"call",
        configuration = c"configuration",
        array_like_classes = c"array_like_classes",
        ensure_cached = c"ensure_cached!",
        except = c"except",
        extract = c"extract",
        extractor = c"extractor",
        generate = c"generate",
        hashify = c"hashify",
        if_callable = c"if_callable",
        unless_callable = c"unless_callable",
        index = c"[]",
        is_empty = c"empty?",
        jsonify = c"jsonify",
        map = c"map",
        merge = c"merge",
        method = c"method",
        name = c"name",
        options = c"options",
        owner = c"owner",
        parameters = c"parameters",
        plain_to_json = c"plain_to_json?",
        pre_render = c"pre_render",
        start = c"start",
        strftime = c"strftime",
        to_s = c"to_s",
        transform = c"transform",
        view_collection = c"view_collection",
        iv_array_like = c"@_array_like_classes",
        iv_association_default = c"@association_default",
        iv_cache = c"@cache",
        iv_configuration = c"@_configuration",
        iv_datetime_format = c"@datetime_format",
        iv_extensions = c"@extensions",
        iv_extractor = c"@extractor",
        iv_field_default = c"@field_default",
        iv_generator = c"@generator",
        iv_method = c"@method",
        iv_plan = c"__blueprinter_rs_plan",
        iv_view_collection = c"@_view_collection",
    }
    syms {
        sym_block = c"block",
        sym_blueprint = c"blueprint",
        sym_datetime_format = c"datetime_format",
        sym_default = c"default",
        sym_default_if = c"default_if",
        sym_exclude_if_nil = c"exclude_if_nil",
        sym_fields = c"fields",
        sym_full_mark = c"full_mark",
        sym_generate = c"generate",
        sym_hashify = c"hashify",
        sym_local_options = c"local_options",
        sym_meta = c"meta",
        sym_opt = c"opt",
        sym_options = c"options",
        sym_req = c"req",
        sym_rest = c"rest",
        sym_root = c"root",
        sym_transformers = c"transformers",
        sym_view = c"view",
        sym_view_name = c"view_name",
    }
    consts {
        blueprinter = c"Blueprinter",
        native = c"BlueprinterRs",
        rendering = c"BlueprinterRs::Rendering",
        base = c"Blueprinter::Base",
        json = c"JSON",
        object_class = c"Object",
        auto_extractor = c"Blueprinter::AutoExtractor",
        hash_extractor = c"Blueprinter::HashExtractor",
        send_extractor = c"Blueprinter::PublicSendExtractor",
        assoc_extractor = c"Blueprinter::AssociationExtractor",
        invalid_root = c"Blueprinter::Errors::InvalidRoot",
        meta_requires_root = c"Blueprinter::Errors::MetaRequiresRoot",
        unknown_view = c"Blueprinter::Errors::UnknownView",
        invalid_datetime = c"Blueprinter::DateTimeFormatter::InvalidDateTimeFormatterError",
    }
}

#[inline(always)]
pub fn g() -> &'static Globals {
    unsafe { &*addr_of_mut!(GLOBALS) }
}

unsafe fn intern(name: &CStr) -> ID {
    rb_intern(name.as_ptr())
}

#[inline(always)]
pub fn truthy(v: VALUE) -> bool {
    v & !NIL != 0
}

#[inline(always)]
pub unsafe fn is_a(v: VALUE, ty: ruby_value_type) -> bool {
    !SPECIAL_CONST_P(v) && RB_BUILTIN_TYPE(v) == ty
}

/// The object's class, or its singleton class when it has one.
#[inline(always)]
pub unsafe fn class_of(v: VALUE) -> VALUE {
    if SPECIAL_CONST_P(v) {
        rb_obj_class(v)
    } else {
        (*(v as *const RBasic)).klass
    }
}

#[inline(always)]
pub unsafe fn is_string(v: VALUE) -> bool {
    is_a(v, ruby_value_type::RUBY_T_STRING)
}

#[inline(always)]
pub unsafe fn is_array(v: VALUE) -> bool {
    is_a(v, ruby_value_type::RUBY_T_ARRAY)
}

#[inline(always)]
pub unsafe fn is_hash(v: VALUE) -> bool {
    is_a(v, ruby_value_type::RUBY_T_HASH)
}

#[inline(always)]
pub unsafe fn is_symbol(v: VALUE) -> bool {
    STATIC_SYM_P(v) || is_a(v, ruby_value_type::RUBY_T_SYMBOL)
}

#[inline(always)]
pub unsafe fn send0(recv: VALUE, mid: ID) -> VALUE {
    rb_funcallv(recv, mid, 0, std::ptr::null())
}

#[inline(always)]
pub unsafe fn send1(recv: VALUE, mid: ID, arg: VALUE) -> VALUE {
    rb_funcallv(recv, mid, 1, &arg)
}

/// Keeps a Ruby object visible to the conservative stack scan up to this point.
#[inline(always)]
pub fn keep_alive(v: VALUE) {
    std::hint::black_box(&v);
}

/// True when the String's bytes can be copied into a UTF-8 document unchanged.
#[inline]
pub unsafe fn is_clean_utf8(s: VALUE) -> bool {
    const CODERANGE_7BIT: usize = 1 << 20;
    const CODERANGE_VALID: usize = 1 << 21;
    const CODERANGE_MASK: usize = CODERANGE_7BIT | CODERANGE_VALID;

    let encoding = rb_enc_get_index(s);
    if encoding != rb_utf8_encindex() && encoding != rb_usascii_encindex() {
        return false;
    }
    let mut range = (*(s as *const RBasic)).flags as usize & CODERANGE_MASK;
    if range == 0 {
        range = rb_enc_str_coderange(s) as usize & CODERANGE_MASK;
    }
    range == CODERANGE_7BIT || range == CODERANGE_VALID
}

#[cold]
#[inline(never)]
pub unsafe fn raise(class: VALUE, message: &CStr) -> ! {
    rb_exc_raise(rb_exc_new_cstr(class, message.as_ptr() as *const c_char));
}

/// Raises an error class with its own default message.
#[cold]
#[inline(never)]
pub unsafe fn raise_default(class: VALUE) -> ! {
    rb_exc_raise(rb_class_new_instance(0, std::ptr::null(), class));
}
