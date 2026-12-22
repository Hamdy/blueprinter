//! Blueprinter's render path in Rust.
//!
//! Ruby exceptions unwind through these frames with `longjmp`, which skips destructors. Every frame that can call back
//! into Ruby therefore holds only plain data: all growable memory belongs either to a Ruby object or to a `Plan`.

mod out;
mod plan;
mod ruby;

use out::Out;
use plan::*;
use rb_sys::*;
use ruby::*;
use std::os::raw::{c_int, c_long};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// `JSON.generate` refuses documents nested deeper than this.
const MAX_JSON_DEPTH: u32 = 100;
/// Views up to this many fields collect their values on the stack before filling the result Hash.
const STACK_FIELDS: usize = 32;

/// One render's state. The configuration is read once, when the render starts.
struct Ctx {
    out: Out,
    depth: u32,
    datetime_format: VALUE,
    field_default: VALUE,
    association_default: VALUE,
    array_like: VALUE,
    extensions: VALUE,
}

/// `local_options` for one `hashify` call, built only if something asks for them.
struct Opts {
    parent: *mut Opts,
    /// What `hashify` was given. Zero until needed.
    base: VALUE,
    /// `base` plus `view:`. Zero until needed.
    full: VALUE,
    view: VALUE,
    /// The options passed to `render`, still holding `:view`, `:root`, and `:meta`. Zero when there are none.
    render_options: VALUE,
}

impl Opts {
    fn new(view: VALUE) -> Self {
        Opts {
            parent: std::ptr::null_mut(),
            base: 0,
            full: 0,
            view,
            render_options: 0,
        }
    }

    unsafe fn base(&mut self) -> VALUE {
        if self.base == 0 {
            self.base = if self.parent.is_null() {
                self.stripped()
            } else {
                (*self.parent).full()
            };
        }
        self.base
    }

    #[inline]
    unsafe fn full(&mut self) -> VALUE {
        if self.full == 0 {
            self.build_full();
        }
        self.full
    }

    #[inline(never)]
    unsafe fn build_full(&mut self) {
        let hash = if self.base == 0 && self.parent.is_null() {
            self.stripped()
        } else {
            rb_hash_dup(self.base())
        };
        rb_hash_aset(hash, g().sym_view, self.view);
        self.full = hash;
    }

    unsafe fn stripped(&self) -> VALUE {
        let g = g();
        if self.render_options == 0 {
            return rb_hash_new();
        }
        let hash = rb_hash_dup(self.render_options);
        for key in [g.sym_view, g.sym_root, g.sym_meta] {
            rb_hash_delete(hash, key);
        }
        hash
    }
}

unsafe fn configuration() -> VALUE {
    let g = g();
    match rb_ivar_get(g.blueprinter, g.iv_configuration) {
        NIL => send0(g.blueprinter, g.configuration),
        config => config,
    }
}

impl Ctx {
    unsafe fn new(config: VALUE) -> Self {
        let g = g();
        let mut array_like = rb_ivar_get(config, g.iv_array_like);
        if array_like == NIL {
            array_like = send0(config, g.array_like_classes);
        }
        Ctx {
            out: Out::empty(),
            depth: 0,
            datetime_format: rb_ivar_get(config, g.iv_datetime_format),
            field_default: rb_ivar_get(config, g.iv_field_default),
            association_default: rb_ivar_get(config, g.iv_association_default),
            array_like,
            extensions: rb_ivar_get(config, g.iv_extensions),
        }
    }

    unsafe fn is_array_like(&self, v: VALUE) -> bool {
        if is_array(v) {
            return true;
        }
        // The first class is always Array.
        (1..RARRAY_LEN(self.array_like))
            .any(|i| rb_obj_is_kind_of(v, rb_ary_entry(self.array_like, i)) == QTRUE)
    }

    unsafe fn pre_render(&self, mut object: VALUE, klass: VALUE, opts: &mut Opts) -> VALUE {
        let g = g();
        let list = rb_ivar_get(self.extensions, g.iv_extensions);
        if !is_array(list) {
            let args = [object, klass, opts.view, opts.base()];
            return rb_funcallv(self.extensions, g.pre_render, 4, args.as_ptr());
        }
        let mut i = 0;
        while i < RARRAY_LEN(list) {
            let args = [object, klass, opts.view, opts.base()];
            object = rb_funcallv(rb_ary_entry(list, i), g.pre_render, 4, args.as_ptr());
            i += 1;
        }
        object
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Reading values
// ---------------------------------------------------------------------------------------------------------------------

#[inline]
unsafe fn cond_holds(f: &FieldPlan, cond: Cond, object: VALUE, opts: &mut Opts) -> bool {
    let (callable, options) = match cond {
        Cond::Short(c) => (c, NIL),
        Cond::Full(c) => (c, opts.full()),
        Cond::None | Cond::Unresolved => return false,
    };
    let args = [f.name, object, options];
    let result = if let Cond::Short(_) = cond {
        rb_proc_call_with_block(callable, 2, args.as_ptr(), NIL)
    } else {
        rb_funcallv(callable, g().call, 3, args.as_ptr())
    };
    truthy(result)
}

#[inline(always)]
unsafe fn skip(f: &FieldPlan, object: VALUE, opts: &mut Opts) -> bool {
    let mut cond = f.if_cond.get();
    if cond != Cond::None {
        if cond == Cond::Unresolved {
            cond = resolve_cond(f, &f.if_cond, g().if_callable);
        }
        if cond != Cond::None && !cond_holds(f, cond, object, opts) {
            return true;
        }
    }
    cond = f.unless_cond.get();
    if cond == Cond::None {
        return false;
    }
    if cond == Cond::Unresolved {
        cond = resolve_cond(f, &f.unless_cond, g().unless_callable);
    }
    cond != Cond::None && cond_holds(f, cond, object, opts)
}

unsafe fn call_block(f: &FieldPlan, object: VALUE, opts: &mut Opts) -> VALUE {
    // A lone Array argument would be spread over a `|a,|` block, so Arrays always take the full call.
    if f.block_call == BlockCall::Symbol
        || (f.block_call == BlockCall::ObjectOnly && !is_array(object))
    {
        return rb_proc_call_with_block(f.block, 1, &object, NIL);
    }
    let args = [object, opts.full()];
    rb_proc_call_with_block_kw(f.block, 2, args.as_ptr(), NIL, PASS_KEYWORDS)
}

#[inline(always)]
unsafe fn read_hash(f: &FieldPlan, object: VALUE) -> VALUE {
    if is_hash(object) && class_of(object) == rb_cHash {
        rb_hash_aref(object, f.method)
    } else {
        send1(object, g().index, f.method)
    }
}

/// `AutoExtractor#read` plus datetime formatting.
#[inline(always)]
unsafe fn read_auto(ctx: &Ctx, f: &FieldPlan, object: VALUE, opts: &mut Opts) -> VALUE {
    let value = if f.block != 0 {
        call_block(f, object, opts)
    } else if is_hash(object) {
        read_hash(f, object)
    } else {
        rb_funcallv_public(object, f.mid, 0, std::ptr::null())
    };
    if (f.datetime_format != 0 || ctx.datetime_format != NIL) && value != NIL {
        format_datetime(ctx, f, value)
    } else {
        value
    }
}

unsafe fn format_datetime(ctx: &Ctx, f: &FieldPlan, value: VALUE) -> VALUE {
    let g = g();
    if rb_respond_to(value, g.strftime) == 0 {
        if f.datetime_format != 0 {
            raise(g.invalid_datetime, c"Cannot format invalid DateTime object");
        }
        return value;
    }
    let format = if f.datetime_format != 0 {
        f.datetime_format
    } else {
        ctx.datetime_format
    };
    if is_string(format) {
        send1(value, g.strftime, format)
    } else if rb_obj_is_proc(format) == QTRUE {
        send1(format, g.call, value)
    } else {
        let message =
            rb_str_new_cstr(c"Cannot format DateTime object with invalid formatter: ".as_ptr());
        rb_str_append(message, rb_obj_as_string(rb_obj_class(format)));
        rb_exc_raise(rb_exc_new_str(g.invalid_datetime, message));
    }
}

#[inline(always)]
unsafe fn use_default(ctx: &Ctx, f: &FieldPlan, value: VALUE) -> bool {
    match f.default_if {
        EmptyType::Nil => value == NIL,
        EmptyType::Never => false,
        EmptyType::Collection => ctx.is_array_like(value) && truthy(send0(value, g().is_empty)),
        EmptyType::Hash => is_hash(value) && truthy(send0(value, g().is_empty)),
        EmptyType::String => {
            let s = if is_string(value) {
                value
            } else {
                send0(value, g().to_s)
            };
            is_string(s) && RSTRING_LEN(s) == 0
        }
    }
}

unsafe fn extract_custom(f: &FieldPlan, object: VALUE, opts: &mut Opts) -> VALUE {
    let args = [f.method, object, opts.full(), f.options];
    rb_funcallv(f.extractor, g().extract, 4, args.as_ptr())
}

#[inline(always)]
unsafe fn extract_field(ctx: &Ctx, f: &FieldPlan, object: VALUE, opts: &mut Opts) -> VALUE {
    match f.kind {
        Kind::Auto => {
            let value = read_auto(ctx, f, object, opts);
            if !use_default(ctx, f, value) {
                value
            } else if f.default != UNDEF {
                f.default
            } else {
                ctx.field_default
            }
        }
        Kind::Hash => read_hash(f, object),
        Kind::Send => rb_funcallv_public(object, f.mid, 0, std::ptr::null()),
        _ => extract_custom(f, object, opts),
    }
}

/// An association's value, before its blueprint is applied.
enum Associated {
    /// Render as is; no blueprint applies.
    Default(VALUE),
    Render {
        value: VALUE,
        klass: VALUE,
    },
}

unsafe fn extract_association(
    ctx: &Ctx,
    f: &FieldPlan,
    object: VALUE,
    opts: &mut Opts,
) -> Associated {
    let value = if f.kind == Kind::Assoc {
        match read_auto(ctx, f, object, opts) {
            NIL => ctx.field_default,
            v => v,
        }
    } else {
        extract_custom(f, object, opts)
    };
    if use_default(ctx, f, value) {
        return Associated::Default(if f.default != UNDEF {
            f.default
        } else {
            ctx.association_default
        });
    }
    Associated::Render {
        value,
        klass: f.blueprint,
    }
}

/// Builds the nested blueprint's options, then resolves the blueprint, in the order `AssociationExtractor` does.
#[inline(always)]
unsafe fn nested(
    f: &FieldPlan,
    object: VALUE,
    value: VALUE,
    klass: VALUE,
    opts: &mut Opts,
) -> (Opts, VALUE, bool) {
    let g = g();
    let mut inner = Opts::new(f.view);
    if f.assoc_options == 0 {
        inner.parent = opts;
    } else {
        let extra = if f.assoc_options_callable {
            send1(f.assoc_options, g.call, object)
        } else {
            f.assoc_options
        };
        inner.base = send1(opts.full(), g.merge, extra);
    }
    if !f.blueprint_is_proc {
        return (inner, klass, true);
    }
    let klass = send1(klass, g.call, value);
    let is_blueprint =
        is_a(klass, ruby_value_type::RUBY_T_CLASS) && rb_class_inherited_p(klass, g.base) == QTRUE;
    (inner, klass, is_blueprint)
}

/// Calls a blueprint's own `hashify`, for blueprints that override it.
#[inline(never)]
unsafe fn call_hashify(klass: VALUE, object: VALUE, opts: &mut Opts) -> VALUE {
    let g = g();
    let keywords = rb_hash_new();
    rb_hash_aset(keywords, g.sym_view_name, opts.view);
    rb_hash_aset(keywords, g.sym_local_options, opts.base());
    let args = [object, keywords];
    rb_funcallv_kw(klass, g.hashify, 2, args.as_ptr(), PASS_KEYWORDS)
}

#[cold]
#[inline(never)]
unsafe fn unknown_view(name: VALUE) -> ! {
    let message = rb_str_new_cstr(c"View '".as_ptr());
    rb_str_append(message, rb_obj_as_string(name));
    rb_str_cat_cstr(message, c"' is not defined".as_ptr());
    rb_exc_raise(rb_exc_new_str(g().unknown_view, message));
}

#[inline(always)]
unsafe fn find_view(plan: &Plan, name: VALUE) -> &ViewPlan {
    match plan.view(name) {
        Some(view) => view,
        None => unknown_view(name),
    }
}

/// Walks any array-like object with `map`, handing each element to `each`.
unsafe fn map_each<F: FnMut(VALUE) -> VALUE>(object: VALUE, each: &mut F) -> VALUE {
    unsafe extern "C" fn trampoline<F: FnMut(VALUE) -> VALUE>(
        item: VALUE,
        data: VALUE,
        _argc: c_int,
        _argv: *const VALUE,
        _block: VALUE,
    ) -> VALUE {
        (*(data as *mut F))(item)
    }
    rb_block_call(
        object,
        g().map,
        0,
        std::ptr::null(),
        Some(trampoline::<F>),
        each as *mut F as VALUE,
    )
}

// ---------------------------------------------------------------------------------------------------------------------
// Rendering to a Hash
// ---------------------------------------------------------------------------------------------------------------------

unsafe fn hashify_native(ctx: &mut Ctx, klass: VALUE, object: VALUE, opts: &mut Opts) -> VALUE {
    if ruby_stack_check() != 0 {
        raise(rb_eSysStackError, c"stack level too deep");
    }
    let (plan, owner) = plan_for(klass);
    if !plan.native {
        return call_hashify(klass, object, opts);
    }
    let result = hashify_with(ctx, plan, klass, object, opts);
    keep_alive(owner);
    result
}

unsafe fn hashify_with(
    ctx: &mut Ctx,
    plan: &Plan,
    klass: VALUE,
    object: VALUE,
    opts: &mut Opts,
) -> VALUE {
    let view = find_view(plan, opts.view);
    let object = ctx.pre_render(object, klass, opts);
    if is_array(object) {
        let result = rb_ary_new_capa(RARRAY_LEN(object));
        let mut i = 0;
        while i < RARRAY_LEN(object) {
            rb_ary_push(
                result,
                object_to_hash(ctx, view, rb_ary_entry(object, i), opts),
            );
            i += 1;
        }
        keep_alive(object);
        result
    } else if ctx.is_array_like(object) {
        map_each(object, &mut |item| object_to_hash(ctx, view, item, opts))
    } else {
        object_to_hash(ctx, view, object, opts)
    }
}

unsafe fn hash_value(ctx: &mut Ctx, f: &FieldPlan, object: VALUE, opts: &mut Opts) -> VALUE {
    if f.kind != Kind::Assoc && f.kind != Kind::AssocCustom {
        return extract_field(ctx, f, object, opts);
    }
    match extract_association(ctx, f, object, opts) {
        Associated::Default(value) => value,
        Associated::Render { value, klass } => {
            let (mut inner, klass, is_blueprint) = nested(f, object, value, klass, opts);
            if is_blueprint {
                hashify_native(ctx, klass, value, &mut inner)
            } else {
                call_hashify(klass, value, &mut inner)
            }
        }
    }
}

unsafe fn object_to_hash(ctx: &mut Ctx, view: &ViewPlan, object: VALUE, opts: &mut Opts) -> VALUE {
    let result = rb_hash_new();
    if view.fields.len() <= STACK_FIELDS {
        fill_from_stack(ctx, view, object, opts, result);
    } else {
        for f in view.fields.iter() {
            if skip(f, object, opts) {
                continue;
            }
            let value = hash_value(ctx, f, object, opts);
            if value != NIL || !f.exclude_if_nil {
                rb_hash_aset(result, f.name, value);
            }
        }
    }
    let mut i = 0;
    while i < RARRAY_LEN(view.transformers) {
        let args = [result, object, opts.full()];
        rb_funcallv(
            rb_ary_entry(view.transformers, i),
            g().transform,
            3,
            args.as_ptr(),
        );
        i += 1;
    }
    result
}

/// Inserts every pair at once so the Hash is allocated at its final size.
#[inline(never)]
unsafe fn fill_from_stack(
    ctx: &mut Ctx,
    view: &ViewPlan,
    object: VALUE,
    opts: &mut Opts,
    result: VALUE,
) {
    let mut pairs = [NIL; STACK_FIELDS * 2];
    let mut n = 0;
    for f in view.fields.iter() {
        if skip(f, object, opts) {
            continue;
        }
        let value = hash_value(ctx, f, object, opts);
        if value != NIL || !f.exclude_if_nil {
            pairs[n] = f.name;
            pairs[n + 1] = value;
            n += 2;
            // The collector finds these values by scanning the stack, so they have to be stored there.
            std::hint::black_box(&pairs);
        }
    }
    rb_hash_bulk_insert(n as c_long, pairs.as_ptr(), result);
}

// ---------------------------------------------------------------------------------------------------------------------
// Rendering to JSON
// ---------------------------------------------------------------------------------------------------------------------

#[inline(always)]
unsafe fn enter(ctx: &mut Ctx) {
    ctx.depth += 1;
    if ctx.depth > MAX_JSON_DEPTH {
        nesting_error();
    }
}

/// Lets the json gem raise its own error, whose wording differs between versions.
#[cold]
#[inline(never)]
unsafe fn nesting_error() -> ! {
    let mut nested = rb_ary_new();
    for _ in 0..MAX_JSON_DEPTH {
        let outer = rb_ary_new();
        rb_ary_push(outer, nested);
        nested = outer;
    }
    send1(g().json, g().generate, nested);
    raise(rb_eRuntimeError, c"nesting is too deep");
}

unsafe fn write_blueprint(ctx: &mut Ctx, klass: VALUE, object: VALUE, opts: &mut Opts) {
    let (plan, owner) = plan_for(klass);
    if !plan.native {
        let value = call_hashify(klass, object, opts);
        return write_value(ctx, value);
    }
    let view = find_view(plan, opts.view);
    let object = ctx.pre_render(object, klass, opts);
    if is_array(object) {
        enter(ctx);
        ctx.out.byte(b'[');
        let mut i = 0;
        while i < RARRAY_LEN(object) {
            if i > 0 {
                ctx.out.byte(b',');
            }
            write_object(ctx, view, rb_ary_entry(object, i), opts);
            i += 1;
        }
        ctx.out.byte(b']');
        ctx.depth -= 1;
        keep_alive(object);
    } else if ctx.is_array_like(object) {
        enter(ctx);
        ctx.out.byte(b'[');
        let mut first = true;
        map_each(object, &mut |item| {
            if !first {
                ctx.out.byte(b',');
            }
            first = false;
            write_object(ctx, view, item, opts);
            NIL
        });
        ctx.out.byte(b']');
        ctx.depth -= 1;
    } else {
        write_object(ctx, view, object, opts);
    }
    keep_alive(owner);
}

unsafe fn write_object(ctx: &mut Ctx, view: &ViewPlan, object: VALUE, opts: &mut Opts) {
    if !view.unique_keys || RARRAY_LEN(view.transformers) != 0 {
        let hash = object_to_hash(ctx, view, object, opts);
        return write_value(ctx, hash);
    }
    enter(ctx);
    ctx.out.byte(b'{');
    // Every stored key starts with a comma, which the first one leaves out.
    let mut lead = 1;
    for f in view.fields.iter() {
        if skip(f, object, opts) {
            continue;
        }
        if f.kind != Kind::Assoc && f.kind != Kind::AssocCustom {
            let value = extract_field(ctx, f, object, opts);
            if value == NIL && f.exclude_if_nil {
                continue;
            }
            ctx.out.raw(&f.key[lead..]);
            write_value(ctx, value);
        } else {
            match extract_association(ctx, f, object, opts) {
                Associated::Default(NIL) if f.exclude_if_nil => continue,
                Associated::Default(value) => {
                    ctx.out.raw(&f.key[lead..]);
                    write_value(ctx, value);
                }
                Associated::Render { value, klass } => {
                    let (mut inner, klass, is_blueprint) = nested(f, object, value, klass, opts);
                    if !is_blueprint || !plan_for(klass).0.native {
                        let hash = call_hashify(klass, value, &mut inner);
                        if hash == NIL && f.exclude_if_nil {
                            continue;
                        }
                        ctx.out.raw(&f.key[lead..]);
                        write_value(ctx, hash);
                    } else {
                        ctx.out.raw(&f.key[lead..]);
                        write_blueprint(ctx, klass, value, &mut inner);
                    }
                    keep_alive(value);
                }
            }
        }
        lead = 0;
    }
    ctx.out.byte(b'}');
    ctx.depth -= 1;
}

/// Writes any Ruby value the way `JSON.generate` would.
#[inline]
unsafe fn write_value(ctx: &mut Ctx, v: VALUE) {
    if FIXNUM_P(v) {
        let mut buffer = itoa::Buffer::new();
        return ctx.out.raw(buffer.format(FIX2LONG(v)).as_bytes());
    }
    match v {
        NIL => return ctx.out.raw(b"null"),
        QTRUE => return ctx.out.raw(b"true"),
        QFALSE => return ctx.out.raw(b"false"),
        _ => {}
    }
    if is_string(v) && class_of(v) == rb_cString {
        return write_string(ctx, v);
    }
    write_other(ctx, v)
}

#[inline(never)]
unsafe fn write_other(ctx: &mut Ctx, v: VALUE) {
    if FLONUM_P(v) {
        return write_float(ctx, v);
    }
    if is_symbol(v) {
        return write_string(ctx, rb_sym2str(v));
    }
    let class = class_of(v);
    match RB_BUILTIN_TYPE(v) {
        ruby_value_type::RUBY_T_ARRAY if class == rb_cArray => {
            enter(ctx);
            ctx.out.byte(b'[');
            let mut i = 0;
            while i < RARRAY_LEN(v) {
                if i > 0 {
                    ctx.out.byte(b',');
                }
                write_value(ctx, rb_ary_entry(v, i));
                i += 1;
            }
            ctx.out.byte(b']');
            ctx.depth -= 1;
        }
        ruby_value_type::RUBY_T_HASH if class == rb_cHash => {
            enter(ctx);
            let start = ctx.out.len();
            ctx.out.byte(b'{');
            let mut state = Pairs {
                ctx,
                first: true,
                keys: KeyType::Unknown,
            };
            rb_hash_foreach(v, Some(write_pair), &mut state as *mut Pairs as VALUE);
            let mixed = state.keys == KeyType::Mixed;
            ctx.depth -= 1;
            if mixed {
                ctx.out.rewind(start);
                delegate(ctx, v);
            } else {
                ctx.out.byte(b'}');
            }
        }
        ruby_value_type::RUBY_T_FLOAT => write_float(ctx, v),
        ruby_value_type::RUBY_T_BIGNUM => append(ctx, rb_big2str(v, 10)),
        _ => write_object_value(ctx, v, class),
    }
    keep_alive(v);
}

#[derive(Clone, Copy, PartialEq)]
enum KeyType {
    Unknown,
    String,
    Symbol,
    /// Keys of different types can turn into the same text, which each json version handles in its own way.
    Mixed,
}

struct Pairs {
    ctx: *mut Ctx,
    first: bool,
    keys: KeyType,
}

unsafe extern "C" fn write_pair(key: VALUE, value: VALUE, arg: VALUE) -> c_int {
    let pairs = &mut *(arg as *mut Pairs);
    let ctx = &mut *pairs.ctx;
    let (name, key_type) = if is_string(key) {
        (key, KeyType::String)
    } else if is_symbol(key) {
        (rb_sym2str(key), KeyType::Symbol)
    } else {
        (NIL, KeyType::Mixed)
    };
    if key_type == KeyType::Mixed || (pairs.keys != key_type && pairs.keys != KeyType::Unknown) {
        pairs.keys = KeyType::Mixed;
        return 1; // ST_STOP
    }
    pairs.keys = key_type;
    if !pairs.first {
        ctx.out.byte(b',');
    }
    pairs.first = false;
    write_string(ctx, name);
    ctx.out.byte(b':');
    write_value(ctx, value);
    0 // ST_CONTINUE
}

#[inline]
unsafe fn write_string(ctx: &mut Ctx, s: VALUE) {
    if is_clean_utf8(s) {
        ctx.out
            .quoted(RSTRING_PTR(s) as *const u8, RSTRING_LEN(s) as usize);
        keep_alive(s);
    } else {
        delegate(ctx, s);
    }
}

unsafe fn write_float(ctx: &mut Ctx, v: VALUE) {
    let f = rb_float_value(v);
    let size = f.abs();
    // Inside this range every json version prints plain decimals. Outside it, notation varies by version.
    if (1e-4..1e15).contains(&size) || size == 0.0 {
        let mut buffer = ryu::Buffer::new();
        ctx.out.raw(buffer.format_finite(f).as_bytes());
    } else {
        delegate(ctx, v);
    }
}

/// Times, dates, decimals, and application objects. Those without their own `to_json` are written as `to_s`.
unsafe fn write_object_value(ctx: &mut Ctx, v: VALUE, class: VALUE) {
    if truthy(send1(g().native, g().plain_to_json, class)) {
        let s = send0(v, g().to_s);
        if is_string(s) {
            return write_string(ctx, s);
        }
    }
    delegate(ctx, v);
}

/// Hands one value to the json gem and copies the result.
#[inline(never)]
unsafe fn delegate(ctx: &mut Ctx, v: VALUE) {
    append(ctx, send1(g().json, g().generate, v));
}

unsafe fn append(ctx: &mut Ctx, s: VALUE) {
    ctx.out.raw(std::slice::from_raw_parts(
        RSTRING_PTR(s) as *const u8,
        RSTRING_LEN(s) as usize,
    ));
    keep_alive(s);
}

// ---------------------------------------------------------------------------------------------------------------------
// Ruby methods
// ---------------------------------------------------------------------------------------------------------------------

/// What `render` and its siblings were called with.
struct Call {
    object: VALUE,
    root: VALUE,
    meta: VALUE,
    opts: Opts,
}

/// `None` when the options aren't a plain Hash, which the Ruby implementation handles.
unsafe fn parse(argc: c_int, argv: *const VALUE) -> Option<Call> {
    let g = g();
    if !(1..=2).contains(&argc) {
        rb_error_arity(argc, 1, 2);
    }
    let mut call = Call {
        object: *argv,
        root: NIL,
        meta: NIL,
        opts: Opts::new(g.sym_default),
    };
    if argc == 2 {
        let options = *argv.add(1);
        if !is_hash(options) || class_of(options) != rb_cHash {
            return None;
        }
        if rb_hash_size_num(options) != 0 {
            let view = rb_hash_aref(options, g.sym_view);
            if truthy(view) {
                call.opts.view = view;
            }
            call.root = rb_hash_aref(options, g.sym_root);
            call.meta = rb_hash_aref(options, g.sym_meta);
            call.opts.render_options = options;
        }
    }
    Some(call)
}

unsafe fn is_meta(root: VALUE) -> bool {
    let name = if is_symbol(root) {
        rb_sym2str(root)
    } else {
        root
    };
    std::slice::from_raw_parts(RSTRING_PTR(name) as *const u8, RSTRING_LEN(name) as usize)
        == b"meta"
}

unsafe fn check_wrapper(call: &Call) {
    let g = g();
    if truthy(call.root) {
        if !is_string(call.root) && !is_symbol(call.root) {
            raise_default(g.invalid_root);
        }
    } else if truthy(call.meta) {
        raise_default(g.meta_requires_root);
    }
}

unsafe fn build_hash(ctx: &mut Ctx, klass: VALUE, call: &mut Call) -> VALUE {
    let body = hashify_native(ctx, klass, call.object, &mut call.opts);
    check_wrapper(call);
    if !truthy(call.root) {
        return body;
    }
    let wrapped = rb_hash_new();
    rb_hash_aset(wrapped, call.root, body);
    if truthy(call.meta) {
        rb_hash_aset(wrapped, g().sym_meta, call.meta);
    }
    wrapped
}

/// How much JSON may be written between garbage collections.
///
/// A render allocates one object, so Ruby sees no reason to collect until malloc has handed out 16 to 32 MB, and
/// finished documents pile up until then. Asking for a minor collection sooner keeps the process small.
const GARBAGE_LIMIT: usize = 4 << 20;

// Only touched while holding the GVL, so relaxed loads and stores are enough.
static WRITTEN_BYTES: AtomicUsize = AtomicUsize::new(0);
static WRITTEN_GC_COUNT: AtomicUsize = AtomicUsize::new(0);

#[cold]
#[inline(never)]
unsafe fn collect_garbage() {
    if truthy(rb_gc_disable()) {
        return; // The app turned collection off, so leave it off.
    }
    rb_gc_enable();
    let keywords = rb_hash_new();
    rb_hash_aset(keywords, g().sym_full_mark, QFALSE);
    rb_funcallv_kw(rb_mGC, g().start, 1, &keywords, PASS_KEYWORDS);
}

/// Called before a render allocates its buffer, when the caller has usually let go of the previous document.
#[inline(always)]
unsafe fn limit_garbage() {
    if WRITTEN_BYTES.load(Relaxed) < GARBAGE_LIMIT {
        return;
    }
    if rb_gc_count() as usize == WRITTEN_GC_COUNT.load(Relaxed) {
        collect_garbage();
    }
    WRITTEN_BYTES.store(0, Relaxed);
    WRITTEN_GC_COUNT.store(rb_gc_count() as usize, Relaxed);
}

unsafe extern "C" fn render(argc: c_int, argv: *const VALUE, klass: VALUE) -> VALUE {
    let g = g();
    let config = configuration();
    let mut call = match parse(argc, argv) {
        Some(call) => call,
        None => return rb_call_super(argc, argv),
    };
    let mut ctx = Ctx::new(config);
    let default_generator = rb_ivar_get(config, g.iv_generator) == g.json
        && rb_ivar_get(config, g.iv_method) == g.sym_generate;
    let root_ok = !truthy(call.root) || is_string(call.root) || is_symbol(call.root);
    // A root called "meta" next to `meta:` is one key written twice, which only a Hash resolves.
    let colliding = truthy(call.meta) && root_ok && truthy(call.root) && is_meta(call.root);
    if !default_generator || !root_ok || colliding {
        let hash = build_hash(&mut ctx, klass, &mut call);
        return send1(config, g.jsonify, hash);
    }

    let (plan, owner) = plan_for(klass);
    let view = if plan.native {
        plan.view(call.opts.view)
    } else {
        None
    };
    let count = if is_array(call.object) {
        (RARRAY_LEN(call.object) as usize).max(1)
    } else {
        1
    };
    let estimate = view.map_or(0, |v| v.avg_bytes.get());
    limit_garbage();
    ctx.out = Out::with_capacity(estimate.saturating_mul(count) + estimate / 8 + 64);

    if truthy(call.root) {
        enter(&mut ctx);
        ctx.out.byte(b'{');
        let name = if is_symbol(call.root) {
            rb_sym2str(call.root)
        } else {
            call.root
        };
        write_string(&mut ctx, name);
        ctx.out.byte(b':');
    }
    let body_start = ctx.out.len();
    write_blueprint(&mut ctx, klass, call.object, &mut call.opts);
    if let Some(view) = view {
        // Rounded up, and never far above the latest render, so one huge object doesn't inflate later buffers.
        view.avg_bytes
            .set(((ctx.out.len() - body_start) / count + 2).min(1 << 20));
    }
    check_wrapper(&call);
    if truthy(call.root) {
        if truthy(call.meta) {
            ctx.out.raw(b",\"meta\":");
            write_value(&mut ctx, call.meta);
        }
        ctx.out.byte(b'}');
    }
    keep_alive(owner);
    WRITTEN_BYTES.store(WRITTEN_BYTES.load(Relaxed) + ctx.out.len(), Relaxed);
    ctx.out.finish()
}

unsafe extern "C" fn render_as_hash(argc: c_int, argv: *const VALUE, klass: VALUE) -> VALUE {
    match parse(argc, argv) {
        Some(mut call) => build_hash(&mut Ctx::new(configuration()), klass, &mut call),
        None => rb_call_super(argc, argv),
    }
}

unsafe extern "C" fn render_as_json(argc: c_int, argv: *const VALUE, klass: VALUE) -> VALUE {
    match parse(argc, argv) {
        Some(mut call) => {
            let hash = build_hash(&mut Ctx::new(configuration()), klass, &mut call);
            send0(hash, g().as_json)
        }
        None => rb_call_super(argc, argv),
    }
}

/// `hashify(object, view_name:, local_options:)`
unsafe extern "C" fn hashify(argc: c_int, argv: *const VALUE, klass: VALUE) -> VALUE {
    let g = g();
    let has_keywords = argc > 0 && rb_keyword_given_p() != 0;
    let positional = argc - has_keywords as c_int;
    if positional != 1 {
        rb_error_arity(positional, 1, 1);
    }
    let keywords = if has_keywords {
        rb_hash_dup(*argv.add(1))
    } else {
        rb_hash_new()
    };
    let ids = [rb_sym2id(g.sym_view_name), rb_sym2id(g.sym_local_options)];
    let mut values = [NIL; 2];
    rb_get_kwargs(keywords, ids.as_ptr(), 2, 0, values.as_mut_ptr());

    let mut opts = Opts::new(values[0]);
    opts.base = values[1];
    let (plan, owner) = plan_for(klass);
    // Reached through `super` when a blueprint overrides `hashify`, so this must not dispatch back to the override.
    let result = hashify_with(
        &mut Ctx::new(configuration()),
        plan,
        klass,
        *argv,
        &mut opts,
    );
    keep_alive(owner);
    result
}

type Method = unsafe extern "C" fn(c_int, *const VALUE, VALUE) -> VALUE;

#[no_mangle]
pub unsafe extern "C" fn Init_blueprinter_rs() {
    let g = init_globals();
    let methods: [(&std::ffi::CStr, Method); 4] = [
        (c"render", render),
        (c"render_as_hash", render_as_hash),
        (c"render_as_json", render_as_json),
        (c"hashify", hashify),
    ];
    for (name, function) in methods {
        let function = std::mem::transmute::<Method, unsafe extern "C" fn() -> VALUE>(function);
        rb_define_method(g.rendering, name.as_ptr(), Some(function), -1);
    }
}
