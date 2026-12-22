//! Compiled views.
//!
//! A `Plan` belongs to one `ViewCollection` and turns each view's field list into flat structs, so a render never looks
//! anything up in a field's options Hash. It is keyed on the collection's frozen snapshot: when Blueprinter discards the
//! snapshot, the plan no longer matches and is rebuilt.

use crate::out::Out;
use crate::ruby::*;
use rb_sys::*;
use std::cell::{Cell, UnsafeCell};
use std::os::raw::c_void;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// `AutoExtractor`: block, then Hash lookup, then `public_send`.
    Auto,
    Hash,
    Send,
    /// `AssociationExtractor` on top of `AutoExtractor`.
    Assoc,
    /// `AssociationExtractor` on top of a user-defined default extractor.
    AssocCustom,
    /// Any other extractor, called through its Ruby `#extract`.
    Custom,
}

#[derive(Clone, Copy, PartialEq)]
pub enum BlockCall {
    /// `Symbol#to_proc`: receives only the object.
    Symbol,
    /// The block has no parameter that could see the options, so the options Hash is never built for it.
    ObjectOnly,
    Full,
}

#[derive(Clone, Copy, PartialEq)]
pub enum EmptyType {
    Nil,
    Collection,
    Hash,
    String,
    /// An unrecognized `default_if`, which never matches.
    Never,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Cond {
    Unresolved,
    None,
    /// A block that ignores its options argument.
    Short(VALUE),
    Full(VALUE),
}

pub struct FieldPlan {
    pub field: VALUE,
    pub name: VALUE,
    pub method: VALUE,
    pub mid: ID,
    /// `,"name":`, already escaped.
    pub key: Box<[u8]>,
    pub kind: Kind,
    pub extractor: VALUE,
    pub options: VALUE,
    /// Zero when there is no block.
    pub block: VALUE,
    pub block_call: BlockCall,
    /// Zero when the field sets no format.
    pub datetime_format: VALUE,
    /// `UNDEF` when the field sets no default.
    pub default: VALUE,
    pub default_if: EmptyType,
    pub exclude_if_nil: bool,
    pub if_cond: Cell<Cond>,
    pub unless_cond: Cell<Cond>,
    pub blueprint: VALUE,
    pub blueprint_is_proc: bool,
    pub view: VALUE,
    /// Zero when the association passes no extra options.
    pub assoc_options: VALUE,
    pub assoc_options_callable: bool,
}

pub struct ViewPlan {
    pub name: VALUE,
    pub ready: bool,
    pub fields: Vec<FieldPlan>,
    pub transformers: VALUE,
    /// False when two fields could share an output key, which only a Hash resolves correctly.
    pub unique_keys: bool,
    /// Running estimate of one rendered object's size, used to size the buffer.
    pub avg_bytes: Cell<usize>,
}

pub struct Plan {
    snapshot: VALUE,
    /// False when the blueprint overrides `hashify`, which must then be called.
    pub native: bool,
    /// Boxed so a view stays put while a nested render adds another one.
    #[allow(clippy::vec_box)]
    views: UnsafeCell<Vec<Box<ViewPlan>>>,
}

unsafe extern "C" fn plan_mark(ptr: *mut c_void) {
    let plan = &*(ptr as *const Plan);
    rb_gc_mark(plan.snapshot);
    for view in (*plan.views.get()).iter() {
        rb_gc_mark(view.name);
        rb_gc_mark(view.transformers);
        for f in view.fields.iter() {
            for v in [
                f.field,
                f.name,
                f.method,
                f.extractor,
                f.options,
                f.block,
                f.datetime_format,
                f.default,
                f.blueprint,
                f.view,
                f.assoc_options,
            ] {
                if v != 0 && v != UNDEF {
                    rb_gc_mark(v);
                }
            }
            for c in [f.if_cond.get(), f.unless_cond.get()] {
                if let Cond::Short(v) | Cond::Full(v) = c {
                    rb_gc_mark(v);
                }
            }
        }
    }
}

unsafe extern "C" fn plan_free(ptr: *mut c_void) {
    drop(Box::from_raw(ptr as *mut Plan));
}

unsafe extern "C" fn plan_size(ptr: *const c_void) -> size_t {
    let plan = &*(ptr as *const Plan);
    let views = &*plan.views.get();
    let mut size = std::mem::size_of::<Plan>() + views.capacity() * std::mem::size_of::<usize>();
    for v in views.iter() {
        size += std::mem::size_of::<ViewPlan>()
            + v.fields.capacity() * std::mem::size_of::<FieldPlan>();
        size += v.fields.iter().map(|f| f.key.len()).sum::<usize>();
    }
    size as _
}

struct DataType(rb_data_type_t);
unsafe impl Sync for DataType {}

static PLAN_TYPE: DataType = DataType({
    let mut t: rb_data_type_t = unsafe { std::mem::zeroed() };
    t.wrap_struct_name = c"BlueprinterRs::Plan".as_ptr();
    t.function.dmark = Some(plan_mark);
    t.function.dfree = Some(plan_free);
    t.function.dsize = Some(plan_size);
    t.flags = 1; // RUBY_TYPED_FREE_IMMEDIATELY
    t
});

/// The compiled plan for a blueprint class. The second value is the Ruby object that owns it; keep it alive with
/// `keep_alive` for as long as the plan is in use.
#[inline]
pub unsafe fn plan_for<'a>(klass: VALUE) -> (&'a Plan, VALUE) {
    let g = g();
    let mut collection = rb_ivar_get(klass, g.iv_view_collection);
    if collection == NIL {
        collection = send0(klass, g.view_collection);
    }
    let snapshot = rb_ivar_get(collection, g.iv_cache);
    let owner = rb_ivar_get(collection, g.iv_plan);
    if owner != NIL && snapshot != NIL {
        let plan = &*(rb_check_typeddata(owner, &PLAN_TYPE.0) as *const Plan);
        if plan.snapshot == snapshot {
            return (plan, owner);
        }
    }
    build_plan(klass, collection)
}

#[cold]
#[inline(never)]
unsafe fn build_plan<'a>(klass: VALUE, collection: VALUE) -> (&'a Plan, VALUE) {
    let g = g();
    send0(collection, g.ensure_cached);
    let snapshot = rb_ivar_get(collection, g.iv_cache);
    let hashify = send1(klass, g.method, g.sym_hashify);
    let native = send0(hashify, g.owner) == g.rendering;
    let plan = Box::into_raw(Box::new(Plan {
        snapshot,
        native,
        views: UnsafeCell::new(Vec::new()),
    }));
    let owner = rb_data_typed_object_wrap(g.object_class, plan as *mut c_void, &PLAN_TYPE.0);
    rb_ivar_set(collection, g.iv_plan, owner);
    (&*plan, owner)
}

impl Plan {
    /// Finds a view, compiling it on first use. `None` means the blueprint has no such view.
    #[inline]
    pub unsafe fn view(&self, name: VALUE) -> Option<&ViewPlan> {
        for view in (*self.views.get()).iter() {
            if view.name == name && view.ready {
                return Some(view);
            }
        }
        self.compile(name)
    }

    #[cold]
    #[inline(never)]
    unsafe fn compile(&self, name: VALUE) -> Option<&ViewPlan> {
        let g = g();
        let fields = rb_hash_lookup(rb_hash_aref(self.snapshot, g.sym_fields), name);
        if fields == NIL {
            return None;
        }
        let transformers = rb_hash_lookup(rb_hash_aref(self.snapshot, g.sym_transformers), name);

        // The view joins the plan before its fields are read, so the garbage collector sees each one as it is added.
        let views = &mut *self.views.get();
        views.retain(|v| v.ready);
        views.push(Box::new(ViewPlan {
            name,
            ready: false,
            fields: Vec::with_capacity(RARRAY_LEN(fields) as usize),
            transformers,
            unique_keys: true,
            avg_bytes: Cell::new(0),
        }));
        let view: *mut ViewPlan = &mut **views.last_mut().unwrap();

        let names = rb_hash_new();
        for i in 0..RARRAY_LEN(fields) {
            let (field, simple_name) = compile_field(rb_ary_entry(fields, i));
            (*view).unique_keys &= simple_name;
            if simple_name {
                rb_hash_aset(names, rb_obj_as_string(field.name), QTRUE);
            }
            (*view).fields.push(field);
        }
        (*view).unique_keys &= rb_hash_size_num(names) as usize == (*view).fields.len();
        (*view).ready = true;
        Some(&*view)
    }
}

unsafe fn compile_field(field: VALUE) -> (FieldPlan, bool) {
    let g = g();
    let name = send0(field, g.name);
    let method = send0(field, g.method);
    let extractor = send0(field, g.extractor);
    let options = send0(field, g.options);
    let opt = |key: VALUE| rb_hash_aref(options, key);
    let opt_or_zero = |key: VALUE| {
        let v = opt(key);
        if truthy(v) {
            v
        } else {
            0
        }
    };

    let named_method = is_symbol(method) || is_string(method);
    let class = class_of(extractor);
    let blueprint = opt(g.sym_blueprint);
    let mut kind = match class {
        _ if !named_method => Kind::Custom,
        c if c == g.auto_extractor => Kind::Auto,
        c if c == g.hash_extractor => Kind::Hash,
        c if c == g.send_extractor => Kind::Send,
        c if c == g.assoc_extractor && truthy(blueprint) => Kind::Assoc,
        _ if extractor == g.auto_extractor => Kind::Auto,
        _ if extractor == g.hash_extractor => Kind::Hash,
        _ if extractor == g.send_extractor => Kind::Send,
        _ => Kind::Custom,
    };
    let mut effective_extractor = extractor;
    if kind == Kind::Assoc {
        let inner = rb_ivar_get(extractor, g.iv_extractor);
        if class_of(inner) != g.auto_extractor {
            kind = Kind::AssocCustom;
            effective_extractor = inner;
        }
    }

    // The default extractor behind an association must not see the association's own defaults.
    let effective_options = if kind == Kind::AssocCustom {
        let copy = rb_hash_dup(options);
        rb_hash_delete(copy, g.sym_default);
        rb_hash_delete(copy, g.sym_default_if);
        copy
    } else {
        options
    };

    let block = opt_or_zero(g.sym_block);
    let block_call = if block == 0 {
        BlockCall::Full
    } else if is_symbol_proc(block) {
        BlockCall::Symbol
    } else if ignores_trailing_argument(block, 1) {
        BlockCall::ObjectOnly
    } else {
        BlockCall::Full
    };

    let assoc_options = opt_or_zero(g.sym_options);
    let (key, simple_name) = compile_key(name);
    let plan = FieldPlan {
        field,
        name,
        method,
        mid: if named_method { rb_to_id(method) } else { 0 },
        key,
        kind,
        extractor: effective_extractor,
        options: effective_options,
        block,
        block_call,
        datetime_format: opt_or_zero(g.sym_datetime_format),
        default: rb_hash_lookup2(options, g.sym_default, UNDEF),
        default_if: empty_type(opt(g.sym_default_if)),
        exclude_if_nil: truthy(opt(g.sym_exclude_if_nil)),
        if_cond: Cell::new(Cond::Unresolved),
        unless_cond: Cell::new(Cond::Unresolved),
        blueprint,
        blueprint_is_proc: rb_obj_is_proc(blueprint) == QTRUE,
        view: match opt(g.sym_view) {
            v if truthy(v) => v,
            _ => g.sym_default,
        },
        assoc_options,
        assoc_options_callable: assoc_options != 0 && rb_respond_to(assoc_options, g.call) != 0,
    };
    (plan, simple_name)
}

/// Escapes an output name once, as `,"name":`. The flag is false when the name has to go through a Hash instead.
unsafe fn compile_key(name: VALUE) -> (Box<[u8]>, bool) {
    let string = if is_symbol(name) {
        rb_sym2str(name)
    } else {
        name
    };
    if !is_string(string) || !is_clean_utf8(string) {
        return (Box::default(), false);
    }
    let mut out = Out::with_capacity(RSTRING_LEN(string) as usize + 32);
    out.byte(b',');
    out.quoted(
        RSTRING_PTR(string) as *const u8,
        RSTRING_LEN(string) as usize,
    );
    out.byte(b':');
    let ruby = out.finish();
    let bytes =
        std::slice::from_raw_parts(RSTRING_PTR(ruby) as *const u8, RSTRING_LEN(ruby) as usize);
    let key = bytes.into();
    keep_alive(ruby);
    (key, true)
}

unsafe fn empty_type(v: VALUE) -> EmptyType {
    if !truthy(v) {
        return EmptyType::Nil;
    }
    if !is_string(v) {
        return EmptyType::Never;
    }
    match std::slice::from_raw_parts(RSTRING_PTR(v) as *const u8, RSTRING_LEN(v) as usize) {
        b"empty_collection" => EmptyType::Collection,
        b"empty_hash" => EmptyType::Hash,
        b"empty_string" => EmptyType::String,
        _ => EmptyType::Never,
    }
}

/// Matches `BlockExtractor#symbol_to_proc?`: parameters are exactly `[[:req], [:rest]]`.
unsafe fn is_symbol_proc(block: VALUE) -> bool {
    let g = g();
    let params = send0(block, g.parameters);
    RARRAY_LEN(params) == 2
        && [g.sym_req, g.sym_rest]
            .iter()
            .enumerate()
            .all(|(i, &kind)| {
                let param = rb_ary_entry(params, i as _);
                RARRAY_LEN(param) == 1 && rb_ary_entry(param, 0) == kind
            })
}

/// True when a block only takes plain positional parameters and has at most `given` of them, so passing one more
/// argument could not change what it does.
unsafe fn ignores_trailing_argument(block: VALUE, given: usize) -> bool {
    let g = g();
    if rb_obj_is_proc(block) != QTRUE || rb_proc_lambda_p(block) == QTRUE {
        return false;
    }
    let params = send0(block, g.parameters);
    RARRAY_LEN(params) as usize <= given
        && (0..RARRAY_LEN(params)).all(|i| rb_ary_entry(rb_ary_entry(params, i), 0) == g.sym_opt)
}

/// Resolves a field's `:if` or `:unless` through `Field`, which owns the lookup rules and remembers the answer.
#[cold]
#[inline(never)]
pub unsafe fn resolve_cond(field: &FieldPlan, cell: &Cell<Cond>, reader: ID) -> Cond {
    let callable = send0(field.field, reader);
    let cond = if !truthy(callable) {
        Cond::None
    } else if ignores_trailing_argument(callable, 2) {
        Cond::Short(callable)
    } else {
        Cond::Full(callable)
    };
    cell.set(cond);
    cond
}
