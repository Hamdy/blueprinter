/*
 * Blueprinter's render path in C.
 *
 * A `plan` belongs to one ViewCollection and turns each view's field list into flat structs, so a render never looks
 * anything up in a field's options Hash. It is keyed on the collection's frozen snapshot: when Blueprinter discards the
 * snapshot, the plan no longer matches and is rebuilt.
 *
 * Ruby exceptions leave these functions with longjmp, so all growable memory belongs to a Ruby object or to a plan.
 */
#include "out.h"
#include <math.h>

#define MAX_JSON_DEPTH 100 /* JSON.generate refuses documents nested deeper than this. */
#define STACK_FIELDS 32    /* Views up to this size collect their values on the stack before filling the Hash. */

/* ---- Interned names and classes -------------------------------------------------------------------------------- */

#define IDS(X)                                                                                                        \
    X(as_json, "as_json") X(call, "call") X(configuration, "configuration")                                           \
    X(array_like_classes, "array_like_classes") X(ensure_cached, "ensure_cached!") X(extract, "extract")              \
    X(extractor, "extractor") X(generate, "generate") X(hashify, "hashify") X(if_callable, "if_callable")             \
    X(unless_callable, "unless_callable") X(index, "[]") X(is_empty, "empty?") X(jsonify, "jsonify") X(map, "map")    \
    X(merge, "merge") X(method, "method") X(name, "name") X(options, "options") X(owner, "owner")                     \
    X(parameters, "parameters") X(plain_to_json, "plain_to_json?") X(pre_render, "pre_render")                        \
    X(start, "start")                                                                                                 \
    X(strftime, "strftime") X(to_s, "to_s") X(transform, "transform") X(view_collection, "view_collection")           \
    X(iv_array_like, "@_array_like_classes") X(iv_association_default, "@association_default") X(iv_cache, "@cache")  \
    X(iv_configuration, "@_configuration") X(iv_datetime_format, "@datetime_format") X(iv_extensions, "@extensions")  \
    X(iv_extractor, "@extractor") X(iv_field_default, "@field_default") X(iv_generator, "@generator")                 \
    X(iv_method, "@method") X(iv_plan, "__blueprinter_c_plan") X(iv_view_collection, "@_view_collection")

#define SYMS(X)                                                                                                       \
    X(block) X(blueprint) X(datetime_format) X(default) X(default_if) X(exclude_if_nil) X(fields) X(generate)         \
    X(hashify) X(local_options) X(meta) X(opt) X(options) X(req) X(rest) X(root) X(transformers) X(view) X(view_name) \
    X(full_mark)

#define CLASSES(X)                                                                                                    \
    X(blueprinter, "Blueprinter") X(native, "BlueprinterC") X(rendering, "BlueprinterC::Rendering")                   \
    X(base, "Blueprinter::Base") X(json, "JSON") X(auto_extractor, "Blueprinter::AutoExtractor")                      \
    X(hash_extractor, "Blueprinter::HashExtractor") X(send_extractor, "Blueprinter::PublicSendExtractor")             \
    X(assoc_extractor, "Blueprinter::AssociationExtractor") X(invalid_root, "Blueprinter::Errors::InvalidRoot")       \
    X(meta_requires_root, "Blueprinter::Errors::MetaRequiresRoot")                                                    \
    X(unknown_view, "Blueprinter::Errors::UnknownView")                                                               \
    X(invalid_datetime, "Blueprinter::DateTimeFormatter::InvalidDateTimeFormatterError")

#define DECLARE_ID(name, text) static ID id_##name;
#define DECLARE_SYM(name) static VALUE sym_##name;
#define DECLARE_CLASS(name, path) static VALUE c_##name;
IDS(DECLARE_ID)
SYMS(DECLARE_SYM)
CLASSES(DECLARE_CLASS)
static int enc_utf8, enc_ascii;

/* ---- Small helpers --------------------------------------------------------------------------------------------- */

HOT_INLINE int is_type(VALUE v, enum ruby_value_type type) { return !SPECIAL_CONST_P(v) && BUILTIN_TYPE(v) == type; }
HOT_INLINE int is_string(VALUE v) { return is_type(v, T_STRING); }
HOT_INLINE int is_array(VALUE v) { return is_type(v, T_ARRAY); }
HOT_INLINE int is_hash(VALUE v) { return is_type(v, T_HASH); }
HOT_INLINE VALUE send0(VALUE recv, ID mid) { return rb_funcallv(recv, mid, 0, NULL); }
HOT_INLINE VALUE send1(VALUE recv, ID mid, VALUE arg) { return rb_funcallv(recv, mid, 1, &arg); }

/* True when the String's bytes can be copied into a UTF-8 document unchanged. */
HOT_INLINE int is_clean_utf8(VALUE s) {
    int encoding = RB_ENCODING_GET(s);
    if (encoding != enc_utf8 && encoding != enc_ascii) return 0;
    int range = RB_ENC_CODERANGE(s);
    if (range == RUBY_ENC_CODERANGE_UNKNOWN) range = rb_enc_str_coderange(s);
    return range == RUBY_ENC_CODERANGE_7BIT || range == RUBY_ENC_CODERANGE_VALID;
}

/* ---- Compiled views -------------------------------------------------------------------------------------------- */

typedef enum {
    KIND_AUTO,         /* AutoExtractor: block, then Hash lookup, then public_send */
    KIND_HASH,
    KIND_SEND,
    KIND_ASSOC,        /* AssociationExtractor on top of AutoExtractor */
    KIND_ASSOC_CUSTOM, /* AssociationExtractor on top of a user-defined default extractor */
    KIND_CUSTOM        /* any other extractor, called through its Ruby #extract */
} kind_t;

typedef enum {
    BLOCK_SYMBOL,      /* Symbol#to_proc: receives only the object */
    BLOCK_OBJECT_ONLY, /* no parameter could see the options, so the options Hash is never built for it */
    BLOCK_FULL
} block_call_t;

typedef enum { EMPTY_NIL, EMPTY_COLLECTION, EMPTY_HASH, EMPTY_STRING, EMPTY_NEVER } empty_t;

typedef enum {
    COND_UNRESOLVED,
    COND_NONE,
    COND_SHORT, /* a block that ignores its options argument */
    COND_FULL
} cond_type_t;

typedef struct {
    cond_type_t type;
    VALUE callable;
} cond_t;

/* VALUE members are 0 when absent, except default_value, which is Qundef. */
typedef struct {
    ID mid;
    VALUE method;
    VALUE block;
    VALUE datetime_format;
    char *key; /* ,"name": already escaped */
    size_t key_len;
    cond_t if_cond;
    cond_t unless_cond;
    kind_t kind;
    block_call_t block_call;
    empty_t default_if;
    char exclude_if_nil;
    char blueprint_is_proc;
    char assoc_options_callable;
    VALUE name;
    VALUE default_value;
    VALUE blueprint;
    VALUE view;
    VALUE assoc_options;
    VALUE field;
    VALUE extractor;
    VALUE options;
} field_plan;

typedef struct view_plan {
    struct view_plan *next;
    VALUE name;
    VALUE transformers;
    field_plan *fields;
    long count;
    size_t avg_bytes; /* one rendered object's estimated size, used to size the buffer */
    char ready;
    char unique_keys; /* false when two fields could share an output key, which only a Hash resolves correctly */
} view_plan;

typedef struct {
    VALUE snapshot;
    view_plan *views;
    char native; /* false when the blueprint overrides hashify, which must then be called */
} plan_t;

static void mark(VALUE v) {
    if (v && v != Qundef) rb_gc_mark(v);
}

static void plan_mark(void *ptr) {
    plan_t *plan = ptr;
    mark(plan->snapshot);
    for (view_plan *view = plan->views; view; view = view->next) {
        mark(view->name);
        mark(view->transformers);
        for (long i = 0; i < view->count; i++) {
            field_plan *f = &view->fields[i];
            VALUE held[] = {f->method, f->block, f->datetime_format, f->if_cond.callable, f->unless_cond.callable,
                            f->name, f->default_value, f->blueprint, f->view, f->assoc_options, f->field,
                            f->extractor, f->options};
            for (size_t j = 0; j < sizeof held / sizeof *held; j++) mark(held[j]);
        }
    }
}

static void plan_free(void *ptr) {
    plan_t *plan = ptr;
    view_plan *view = plan->views;
    while (view) {
        view_plan *next = view->next;
        for (long i = 0; i < view->count; i++) xfree(view->fields[i].key);
        xfree(view->fields);
        xfree(view);
        view = next;
    }
    xfree(plan);
}

static size_t plan_size(const void *ptr) {
    const plan_t *plan = ptr;
    size_t size = sizeof *plan;
    for (const view_plan *view = plan->views; view; view = view->next) {
        size += sizeof *view + (size_t)view->count * sizeof(field_plan);
        for (long i = 0; i < view->count; i++) size += view->fields[i].key_len;
    }
    return size;
}

static const rb_data_type_t plan_type = {
    .wrap_struct_name = "BlueprinterC::Plan",
    .function = {.dmark = plan_mark, .dfree = plan_free, .dsize = plan_size},
    .flags = RUBY_TYPED_FREE_IMMEDIATELY,
};

COLD static plan_t *build_plan(VALUE klass, VALUE collection, VALUE *owner) {
    plan_t *plan;
    send0(collection, id_ensure_cached);
    VALUE snapshot = rb_ivar_get(collection, id_iv_cache);
    int native = send0(send1(klass, id_method, sym_hashify), id_owner) == c_rendering;
    *owner = TypedData_Make_Struct(rb_cObject, plan_t, &plan_type, plan);
    plan->snapshot = snapshot;
    plan->native = (char)native;
    rb_ivar_set(collection, id_iv_plan, *owner);
    return plan;
}

/* The compiled plan for a blueprint class. Keep `owner` alive (RB_GC_GUARD) for as long as the plan is in use. */
static inline plan_t *plan_for(VALUE klass, VALUE *owner) {
    VALUE collection = rb_ivar_get(klass, id_iv_view_collection);
    if (UNLIKELY(NIL_P(collection))) collection = send0(klass, id_view_collection);
    VALUE snapshot = rb_ivar_get(collection, id_iv_cache);
    *owner = rb_ivar_get(collection, id_iv_plan);
    if (LIKELY(!NIL_P(*owner) && !NIL_P(snapshot))) {
        plan_t *plan = rb_check_typeddata(*owner, &plan_type);
        if (LIKELY(plan->snapshot == snapshot)) return plan;
    }
    return build_plan(klass, collection, owner);
}

static VALUE option(VALUE options, VALUE key) {
    VALUE v = rb_hash_aref(options, key);
    return RTEST(v) ? v : 0;
}

static VALUE param_type(VALUE params, long i) { return rb_ary_entry(rb_ary_entry(params, i), 0); }

/* Matches BlockExtractor#symbol_to_proc?: parameters are exactly [[:req], [:rest]]. */
static int is_symbol_proc(VALUE block) {
    VALUE params = send0(block, id_parameters);
    return RARRAY_LEN(params) == 2 && RARRAY_LEN(rb_ary_entry(params, 0)) == 1 && param_type(params, 0) == sym_req &&
           RARRAY_LEN(rb_ary_entry(params, 1)) == 1 && param_type(params, 1) == sym_rest;
}

/*
 * True when a block only takes plain positional parameters and has at most `given` of them, so passing one more
 * argument could not change what it does.
 */
static int ignores_trailing_argument(VALUE block, long given) {
    if (!RTEST(rb_obj_is_proc(block)) || RTEST(rb_proc_lambda_p(block))) return 0;
    VALUE params = send0(block, id_parameters);
    if (RARRAY_LEN(params) > given) return 0;
    for (long i = 0; i < RARRAY_LEN(params); i++) {
        if (param_type(params, i) != sym_opt) return 0;
    }
    return 1;
}

static empty_t empty_type(VALUE v) {
    if (!v) return EMPTY_NIL;
    if (!is_string(v)) return EMPTY_NEVER;
#define NAMED(s) (RSTRING_LEN(v) == sizeof(s) - 1 && memcmp(RSTRING_PTR(v), s, sizeof(s) - 1) == 0)
    if (NAMED("empty_collection")) return EMPTY_COLLECTION;
    if (NAMED("empty_hash")) return EMPTY_HASH;
    if (NAMED("empty_string")) return EMPTY_STRING;
#undef NAMED
    return EMPTY_NEVER;
}

static kind_t extractor_kind(VALUE extractor, VALUE blueprint) {
    VALUE class = CLASS_OF(extractor);
    if (class == c_auto_extractor || extractor == c_auto_extractor) return KIND_AUTO;
    if (class == c_hash_extractor || extractor == c_hash_extractor) return KIND_HASH;
    if (class == c_send_extractor || extractor == c_send_extractor) return KIND_SEND;
    if (class == c_assoc_extractor && blueprint) return KIND_ASSOC;
    return KIND_CUSTOM;
}

/* Escapes an output name once. Returns false when the name has to go through a Hash instead. */
static int compile_key(field_plan *f) {
    VALUE string = SYMBOL_P(f->name) ? rb_sym2str(f->name) : f->name;
    if (!is_string(string) || !is_clean_utf8(string)) return 0;
    out_t out;
    out_init(&out, (size_t)RSTRING_LEN(string) + 32);
    out_byte(&out, ',');
    out_quoted(&out, RSTRING_PTR(string), (size_t)RSTRING_LEN(string));
    out_byte(&out, ':');
    f->key = ALLOC_N(char, out.len);
    memcpy(f->key, out.ptr, out.len);
    f->key_len = out.len;
    RB_GC_GUARD(out.string);
    return 1;
}

/* `f` is zeroed and already part of the plan, so everything stored in it is marked from then on. */
static int compile_field(field_plan *f, VALUE field) {
    f->default_value = Qundef;
    f->field = field;
    f->name = send0(field, id_name);
    f->method = send0(field, id_method);
    f->extractor = send0(field, id_extractor);
    f->options = send0(field, id_options);
    VALUE options = f->options;

    f->blueprint = option(options, sym_blueprint);
    f->blueprint_is_proc = f->blueprint && RTEST(rb_obj_is_proc(f->blueprint));
    int named_method = SYMBOL_P(f->method) || is_string(f->method);
    f->kind = named_method ? extractor_kind(f->extractor, f->blueprint) : KIND_CUSTOM;
    if (named_method) f->mid = rb_to_id(f->method);
    if (f->kind == KIND_ASSOC) {
        VALUE inner = rb_ivar_get(f->extractor, id_iv_extractor);
        if (CLASS_OF(inner) != c_auto_extractor) {
            f->kind = KIND_ASSOC_CUSTOM;
            f->extractor = inner;
            /* The default extractor behind an association must not see the association's own defaults. */
            f->options = rb_hash_dup(options);
            rb_hash_delete(f->options, sym_default);
            rb_hash_delete(f->options, sym_default_if);
        }
    }

    f->block = option(options, sym_block);
    f->block_call = BLOCK_FULL;
    if (f->block) {
        if (is_symbol_proc(f->block)) f->block_call = BLOCK_SYMBOL;
        else if (ignores_trailing_argument(f->block, 1)) f->block_call = BLOCK_OBJECT_ONLY;
    }

    f->datetime_format = option(options, sym_datetime_format);
    f->default_value = rb_hash_lookup2(options, sym_default, Qundef);
    f->default_if = empty_type(option(options, sym_default_if));
    f->exclude_if_nil = option(options, sym_exclude_if_nil) != 0;
    f->view = option(options, sym_view);
    if (!f->view) f->view = sym_default;
    f->assoc_options = option(options, sym_options);
    f->assoc_options_callable = f->assoc_options && rb_respond_to(f->assoc_options, id_call);
    return compile_key(f);
}

/* Compiles a view on first use. NULL means the blueprint has no such view. */
COLD static view_plan *compile_view(plan_t *plan, VALUE name) {
    VALUE fields = rb_hash_lookup(rb_hash_aref(plan->snapshot, sym_fields), name);
    if (NIL_P(fields)) return NULL;

    /* The view joins the plan before its fields are read, so the garbage collector sees each one as it is added. */
    view_plan *view = ZALLOC(view_plan);
    view->name = name;
    view->next = plan->views;
    plan->views = view;
    view->transformers = rb_hash_lookup(rb_hash_aref(plan->snapshot, sym_transformers), name);
    view->unique_keys = 1;
    view->fields = ZALLOC_N(field_plan, RARRAY_LEN(fields) + 1);

    VALUE names = rb_hash_new();
    for (long i = 0; i < RARRAY_LEN(fields); i++) {
        view->count = i + 1;
        if (compile_field(&view->fields[i], rb_ary_entry(fields, i))) {
            rb_hash_aset(names, rb_obj_as_string(view->fields[i].name), Qtrue);
        } else {
            view->unique_keys = 0;
        }
    }
    if ((long)RHASH_SIZE(names) != view->count) view->unique_keys = 0;
    view->ready = 1;
    return view;
}

NORETURN(COLD static void unknown_view(VALUE name));
COLD static void unknown_view(VALUE name) {
    rb_raise(c_unknown_view, "View '%" PRIsVALUE "' is not defined", name);
}

static inline view_plan *find_view(plan_t *plan, VALUE name) {
    for (view_plan *view = plan->views; view; view = view->next) {
        if (view->name == name && view->ready) return view;
    }
    return compile_view(plan, name);
}

static inline view_plan *require_view(plan_t *plan, VALUE name) {
    view_plan *view = find_view(plan, name);
    if (UNLIKELY(!view)) unknown_view(name);
    return view;
}

/* ---- Render state ---------------------------------------------------------------------------------------------- */

/* One render's state. The configuration is read once, when the render starts. */
typedef struct {
    out_t out;
    unsigned depth;
    VALUE datetime_format;
    VALUE field_default;
    VALUE association_default;
    VALUE array_like;
    VALUE extensions;
} ctx_t;

/* `local_options` for one hashify call, built only if something asks for them. Members are 0 until needed. */
typedef struct opts {
    struct opts *parent;
    VALUE base;           /* what hashify was given */
    VALUE full;           /* base plus view: */
    VALUE view;
    VALUE render_options; /* what render was given, still holding :view, :root, and :meta */
} opts_t;

static VALUE opts_stripped(const opts_t *o) {
    if (!o->render_options) return rb_hash_new();
    VALUE hash = rb_hash_dup(o->render_options);
    rb_hash_delete(hash, sym_view);
    rb_hash_delete(hash, sym_root);
    rb_hash_delete(hash, sym_meta);
    return hash;
}

static VALUE opts_full(opts_t *o);

static VALUE opts_base(opts_t *o) {
    if (!o->base) o->base = o->parent ? opts_full(o->parent) : opts_stripped(o);
    return o->base;
}

static VALUE opts_full(opts_t *o) {
    if (!o->full) {
        VALUE hash = !o->base && !o->parent ? opts_stripped(o) : rb_hash_dup(opts_base(o));
        rb_hash_aset(hash, sym_view, o->view);
        o->full = hash;
    }
    return o->full;
}

static VALUE configuration(void) {
    VALUE config = rb_ivar_get(c_blueprinter, id_iv_configuration);
    return NIL_P(config) ? send0(c_blueprinter, id_configuration) : config;
}

static void ctx_init(ctx_t *ctx, VALUE config) {
    memset(ctx, 0, sizeof *ctx);
    ctx->array_like = rb_ivar_get(config, id_iv_array_like);
    if (NIL_P(ctx->array_like)) ctx->array_like = send0(config, id_array_like_classes);
    ctx->datetime_format = rb_ivar_get(config, id_iv_datetime_format);
    ctx->field_default = rb_ivar_get(config, id_iv_field_default);
    ctx->association_default = rb_ivar_get(config, id_iv_association_default);
    ctx->extensions = rb_ivar_get(config, id_iv_extensions);
}

static inline int is_array_like(const ctx_t *ctx, VALUE v) {
    if (is_array(v)) return 1;
    /* The first class is always Array. */
    for (long i = 1; i < RARRAY_LEN(ctx->array_like); i++) {
        if (RTEST(rb_obj_is_kind_of(v, RARRAY_AREF(ctx->array_like, i)))) return 1;
    }
    return 0;
}

static inline VALUE pre_render(const ctx_t *ctx, VALUE object, VALUE klass, opts_t *opts) {
    VALUE list = rb_ivar_get(ctx->extensions, id_iv_extensions);
    if (UNLIKELY(!is_array(list))) {
        VALUE args[] = {object, klass, opts->view, opts_base(opts)};
        return rb_funcallv(ctx->extensions, id_pre_render, 4, args);
    }
    for (long i = 0; i < RARRAY_LEN(list); i++) {
        VALUE args[] = {object, klass, opts->view, opts_base(opts)};
        object = rb_funcallv(RARRAY_AREF(list, i), id_pre_render, 4, args);
    }
    return object;
}

/* ---- Reading values -------------------------------------------------------------------------------------------- */

/* Field owns the rules for finding a condition and remembers the answer. */
COLD static void resolve_cond(const field_plan *f, cond_t *cond, ID reader) {
    VALUE callable = send0(f->field, reader);
    cond_type_t type = COND_NONE;
    if (RTEST(callable)) type = ignores_trailing_argument(callable, 2) ? COND_SHORT : COND_FULL;
    cond->callable = type == COND_NONE ? 0 : callable;
    cond->type = type;
}

static int cond_holds(const field_plan *f, const cond_t *cond, VALUE object, opts_t *opts) {
    VALUE args[] = {f->name, object, Qnil};
    if (cond->type == COND_SHORT) return RTEST(rb_proc_call_with_block(cond->callable, 2, args, Qnil));
    args[2] = opts_full(opts);
    return RTEST(rb_funcallv(cond->callable, id_call, 3, args));
}

HOT_INLINE int skip(field_plan *f, VALUE object, opts_t *opts) {
    if (UNLIKELY(f->if_cond.type != COND_NONE)) {
        if (f->if_cond.type == COND_UNRESOLVED) resolve_cond(f, &f->if_cond, id_if_callable);
        if (f->if_cond.type != COND_NONE && !cond_holds(f, &f->if_cond, object, opts)) return 1;
    }
    if (LIKELY(f->unless_cond.type == COND_NONE)) return 0;
    if (f->unless_cond.type == COND_UNRESOLVED) resolve_cond(f, &f->unless_cond, id_unless_callable);
    return f->unless_cond.type != COND_NONE && cond_holds(f, &f->unless_cond, object, opts);
}

static VALUE call_block(const field_plan *f, VALUE object, opts_t *opts) {
    /* A lone Array argument would be spread over a |a,| block, so Arrays always take the full call. */
    if (f->block_call == BLOCK_SYMBOL || (f->block_call == BLOCK_OBJECT_ONLY && !is_array(object))) {
        return rb_proc_call_with_block(f->block, 1, &object, Qnil);
    }
    VALUE args[] = {object, opts_full(opts)};
    return rb_proc_call_with_block_kw(f->block, 2, args, Qnil, RB_PASS_KEYWORDS);
}

HOT_INLINE VALUE read_hash(const field_plan *f, VALUE object) {
    if (is_hash(object) && RBASIC_CLASS(object) == rb_cHash) return rb_hash_aref(object, f->method);
    return send1(object, id_index, f->method);
}

static VALUE format_datetime(const ctx_t *ctx, const field_plan *f, VALUE value) {
    if (!rb_respond_to(value, id_strftime)) {
        if (f->datetime_format) rb_raise(c_invalid_datetime, "Cannot format invalid DateTime object");
        return value;
    }
    VALUE format = f->datetime_format ? f->datetime_format : ctx->datetime_format;
    if (is_string(format)) return send1(value, id_strftime, format);
    if (RTEST(rb_obj_is_proc(format))) return send1(format, id_call, value);
    rb_raise(c_invalid_datetime, "Cannot format DateTime object with invalid formatter: %" PRIsVALUE,
             rb_obj_class(format));
}

/* AutoExtractor#read plus datetime formatting. */
HOT_INLINE VALUE read_auto(const ctx_t *ctx, const field_plan *f, VALUE object, opts_t *opts) {
    VALUE value;
    if (f->block) value = call_block(f, object, opts);
    else if (is_hash(object)) value = read_hash(f, object);
    else value = rb_funcallv_public(object, f->mid, 0, NULL);
    if (UNLIKELY(f->datetime_format || !NIL_P(ctx->datetime_format)) && !NIL_P(value)) {
        return format_datetime(ctx, f, value);
    }
    return value;
}

HOT_INLINE int use_default(const ctx_t *ctx, const field_plan *f, VALUE value) {
    if (LIKELY(f->default_if == EMPTY_NIL)) return NIL_P(value);
    switch (f->default_if) {
      case EMPTY_COLLECTION: return is_array_like(ctx, value) && RTEST(send0(value, id_is_empty));
      case EMPTY_HASH: return is_hash(value) && RTEST(send0(value, id_is_empty));
      case EMPTY_STRING: {
          VALUE s = is_string(value) ? value : send0(value, id_to_s);
          return is_string(s) && RSTRING_LEN(s) == 0;
      }
      default: return 0;
    }
}

static VALUE extract_custom(const field_plan *f, VALUE object, opts_t *opts) {
    VALUE args[] = {f->method, object, opts_full(opts), f->options};
    return rb_funcallv(f->extractor, id_extract, 4, args);
}

HOT_INLINE VALUE extract_field(const ctx_t *ctx, const field_plan *f, VALUE object, opts_t *opts) {
    if (LIKELY(f->kind == KIND_AUTO)) {
        VALUE value = read_auto(ctx, f, object, opts);
        if (LIKELY(!use_default(ctx, f, value))) return value;
        return f->default_value != Qundef ? f->default_value : ctx->field_default;
    }
    if (f->kind == KIND_HASH) return read_hash(f, object);
    if (f->kind == KIND_SEND) return rb_funcallv_public(object, f->mid, 0, NULL);
    return extract_custom(f, object, opts);
}

HOT_INLINE int is_association(const field_plan *f) { return f->kind == KIND_ASSOC || f->kind == KIND_ASSOC_CUSTOM; }

/* Reads an association's value. Returns false when it is a default to render as is, without a blueprint. */
static int extract_association(const ctx_t *ctx, const field_plan *f, VALUE object, opts_t *opts, VALUE *value) {
    if (f->kind == KIND_ASSOC) {
        *value = read_auto(ctx, f, object, opts);
        if (NIL_P(*value)) *value = ctx->field_default;
    } else {
        *value = extract_custom(f, object, opts);
    }
    if (!use_default(ctx, f, *value)) return 1;
    *value = f->default_value != Qundef ? f->default_value : ctx->association_default;
    return 0;
}

/*
 * Builds the nested blueprint's options, then resolves the blueprint, in the order AssociationExtractor does. Returns
 * false when the result isn't a Blueprinter::Base subclass.
 */
static int nested(const field_plan *f, VALUE object, VALUE value, opts_t *opts, opts_t *inner, VALUE *klass) {
    *inner = (opts_t){.view = f->view};
    if (!f->assoc_options) {
        inner->parent = opts;
    } else {
        VALUE extra = f->assoc_options_callable ? send1(f->assoc_options, id_call, object) : f->assoc_options;
        inner->base = send1(opts_full(opts), id_merge, extra);
    }
    *klass = f->blueprint;
    if (!f->blueprint_is_proc) return 1;
    *klass = send1(f->blueprint, id_call, value);
    return is_type(*klass, T_CLASS) && RTEST(rb_class_inherited_p(*klass, c_base));
}

/* Calls a blueprint's own hashify, for blueprints that override it. */
static VALUE call_hashify(VALUE klass, VALUE object, opts_t *opts) {
    VALUE keywords = rb_hash_new();
    rb_hash_aset(keywords, sym_view_name, opts->view);
    rb_hash_aset(keywords, sym_local_options, opts_base(opts));
    VALUE args[] = {object, keywords};
    return rb_funcallv_kw(klass, id_hashify, 2, args, RB_PASS_KEYWORDS);
}

/* ---- Rendering to a Hash --------------------------------------------------------------------------------------- */

typedef struct {
    ctx_t *ctx;
    view_plan *view;
    opts_t *opts;
    int first;
} each_t;

static VALUE object_to_hash(ctx_t *ctx, view_plan *view, VALUE object, opts_t *opts);

static VALUE hash_each(RB_BLOCK_CALL_FUNC_ARGLIST(item, data)) {
    each_t *each = (each_t *)data;
    return object_to_hash(each->ctx, each->view, item, each->opts);
}

static VALUE hashify_with(ctx_t *ctx, plan_t *plan, VALUE klass, VALUE object, opts_t *opts) {
    view_plan *view = require_view(plan, opts->view);
    object = pre_render(ctx, object, klass, opts);
    if (is_array(object)) {
        VALUE result = rb_ary_new_capa(RARRAY_LEN(object));
        for (long i = 0; i < RARRAY_LEN(object); i++) {
            rb_ary_push(result, object_to_hash(ctx, view, RARRAY_AREF(object, i), opts));
        }
        RB_GC_GUARD(object);
        return result;
    }
    if (is_array_like(ctx, object)) {
        each_t each = {ctx, view, opts, 1};
        return rb_block_call(object, id_map, 0, NULL, hash_each, (VALUE)&each);
    }
    return object_to_hash(ctx, view, object, opts);
}

static VALUE hashify_native(ctx_t *ctx, VALUE klass, VALUE object, opts_t *opts) {
    VALUE owner;
    if (UNLIKELY(ruby_stack_check())) rb_raise(rb_eSysStackError, "stack level too deep");
    plan_t *plan = plan_for(klass, &owner);
    if (!plan->native) return call_hashify(klass, object, opts);
    VALUE result = hashify_with(ctx, plan, klass, object, opts);
    RB_GC_GUARD(owner);
    return result;
}

static inline VALUE hash_value(ctx_t *ctx, const field_plan *f, VALUE object, opts_t *opts) {
    if (!is_association(f)) return extract_field(ctx, f, object, opts);
    VALUE value, klass;
    opts_t inner;
    if (!extract_association(ctx, f, object, opts, &value)) return value;
    if (nested(f, object, value, opts, &inner, &klass)) return hashify_native(ctx, klass, value, &inner);
    return call_hashify(klass, value, &inner);
}

/* Inserts every pair at once so the Hash is allocated at its final size. */
__attribute__((noinline)) static void fill_from_stack(ctx_t *ctx, view_plan *view, VALUE object, opts_t *opts,
                                                      VALUE result) {
    VALUE pairs[STACK_FIELDS * 2];
    long n = 0;
    /* The collector finds these values by scanning the stack, so the compiler has to really store them there. */
    __asm__ volatile("" : : "r"(pairs) : "memory");
    for (long i = 0; i < view->count; i++) {
        field_plan *f = &view->fields[i];
        if (skip(f, object, opts)) continue;
        VALUE value = hash_value(ctx, f, object, opts);
        if (NIL_P(value) && f->exclude_if_nil) continue;
        pairs[n++] = f->name;
        pairs[n++] = value;
    }
    rb_hash_bulk_insert(n, pairs, result);
}

static VALUE object_to_hash(ctx_t *ctx, view_plan *view, VALUE object, opts_t *opts) {
    VALUE result = rb_hash_new();
    if (view->count <= STACK_FIELDS) {
        fill_from_stack(ctx, view, object, opts, result);
    } else {
        for (long i = 0; i < view->count; i++) {
            field_plan *f = &view->fields[i];
            if (skip(f, object, opts)) continue;
            VALUE value = hash_value(ctx, f, object, opts);
            if (!NIL_P(value) || !f->exclude_if_nil) rb_hash_aset(result, f->name, value);
        }
    }
    for (long i = 0; i < RARRAY_LEN(view->transformers); i++) {
        VALUE args[] = {result, object, opts_full(opts)};
        rb_funcallv(RARRAY_AREF(view->transformers, i), id_transform, 3, args);
    }
    return result;
}

/* ---- Rendering to JSON ----------------------------------------------------------------------------------------- */

static void write_value(ctx_t *ctx, VALUE v);

NORETURN(COLD static void nesting_error(void));

/* Lets the json gem raise its own error, whose wording differs between versions. */
COLD static void nesting_error(void) {
    VALUE inner = rb_ary_new();
    for (int i = 0; i < MAX_JSON_DEPTH; i++) inner = rb_ary_new_from_args(1, inner);
    send1(c_json, id_generate, inner);
    rb_raise(rb_eRuntimeError, "nesting is too deep");
}

HOT_INLINE void enter(ctx_t *ctx) {
    if (UNLIKELY(++ctx->depth > MAX_JSON_DEPTH)) nesting_error();
}

static void append(ctx_t *ctx, VALUE s) {
    out_raw(&ctx->out, RSTRING_PTR(s), (size_t)RSTRING_LEN(s));
    RB_GC_GUARD(s);
}

/* Hands one value to the json gem and copies the result. */
__attribute__((noinline)) static void delegate(ctx_t *ctx, VALUE v) { append(ctx, send1(c_json, id_generate, v)); }

static inline void write_string(ctx_t *ctx, VALUE s) {
    if (LIKELY(is_clean_utf8(s))) {
        out_quoted(&ctx->out, RSTRING_PTR(s), (size_t)RSTRING_LEN(s));
        RB_GC_GUARD(s);
    } else {
        delegate(ctx, s);
    }
}

static void write_float(ctx_t *ctx, VALUE v) {
    double f = RFLOAT_VALUE(v), size = f < 0 ? -f : f;
    /* Inside this range every json version prints plain decimals. Outside it, notation varies by version. */
    if (size >= 1e-4 && size < 1e15) {
        if (!out_double(&ctx->out, f)) append(ctx, rb_obj_as_string(v));
    } else if (size == 0) {
        if (signbit(f)) out_byte(&ctx->out, '-');
        OUT_LITERAL(&ctx->out, "0.0");
    } else {
        delegate(ctx, v);
    }
}

typedef struct {
    ctx_t *ctx;
    int first;
    enum { KEYS_UNKNOWN, KEYS_STRING, KEYS_SYMBOL, KEYS_MIXED } keys;
} pairs_t;

static int write_pair(VALUE key, VALUE value, VALUE arg) {
    pairs_t *pairs = (pairs_t *)arg;
    int keys = is_string(key) ? KEYS_STRING : SYMBOL_P(key) ? KEYS_SYMBOL : KEYS_MIXED;
    /* Keys of different types can turn into the same text, which each json version handles in its own way. */
    if (keys == KEYS_MIXED || (pairs->keys != KEYS_UNKNOWN && (int)pairs->keys != keys)) {
        pairs->keys = KEYS_MIXED;
        return ST_STOP;
    }
    pairs->keys = keys;
    if (!pairs->first) out_byte(&pairs->ctx->out, ',');
    pairs->first = 0;
    write_string(pairs->ctx, keys == KEYS_SYMBOL ? rb_sym2str(key) : key);
    out_byte(&pairs->ctx->out, ':');
    write_value(pairs->ctx, value);
    return ST_CONTINUE;
}

static void write_hash(ctx_t *ctx, VALUE v) {
    size_t start = ctx->out.len;
    pairs_t pairs = {ctx, 1, KEYS_UNKNOWN};
    enter(ctx);
    out_byte(&ctx->out, '{');
    rb_hash_foreach(v, write_pair, (VALUE)&pairs);
    ctx->depth--;
    if (pairs.keys == KEYS_MIXED) {
        ctx->out.len = start;
        delegate(ctx, v);
    } else {
        out_byte(&ctx->out, '}');
    }
}

static void write_array(ctx_t *ctx, VALUE v) {
    enter(ctx);
    out_byte(&ctx->out, '[');
    for (long i = 0; i < RARRAY_LEN(v); i++) {
        if (i > 0) out_byte(&ctx->out, ',');
        write_value(ctx, RARRAY_AREF(v, i));
    }
    out_byte(&ctx->out, ']');
    ctx->depth--;
}

/* Times, dates, decimals, and application objects. Those without their own to_json are written as to_s. */
static void write_object_value(ctx_t *ctx, VALUE v) {
    if (RTEST(send1(c_native, id_plain_to_json, CLASS_OF(v)))) {
        VALUE s = send0(v, id_to_s);
        if (is_string(s)) {
            write_string(ctx, s);
            return;
        }
    }
    delegate(ctx, v);
}

__attribute__((noinline)) static void write_other(ctx_t *ctx, VALUE v) {
    if (RB_FLOAT_TYPE_P(v)) {
        write_float(ctx, v);
    } else if (SYMBOL_P(v)) {
        write_string(ctx, rb_sym2str(v));
    } else if (BUILTIN_TYPE(v) == T_ARRAY && RBASIC_CLASS(v) == rb_cArray) {
        write_array(ctx, v);
    } else if (BUILTIN_TYPE(v) == T_HASH && RBASIC_CLASS(v) == rb_cHash) {
        write_hash(ctx, v);
    } else if (BUILTIN_TYPE(v) == T_BIGNUM) {
        append(ctx, rb_big2str(v, 10));
    } else {
        write_object_value(ctx, v);
    }
    RB_GC_GUARD(v);
}

/* Writes any Ruby value the way JSON.generate would. */
static inline void write_value(ctx_t *ctx, VALUE v) {
    if (FIXNUM_P(v)) out_long(&ctx->out, FIX2LONG(v));
    else if (is_string(v) && RBASIC_CLASS(v) == rb_cString) write_string(ctx, v);
    else if (NIL_P(v)) OUT_LITERAL(&ctx->out, "null");
    else if (v == Qtrue) OUT_LITERAL(&ctx->out, "true");
    else if (v == Qfalse) OUT_LITERAL(&ctx->out, "false");
    else write_other(ctx, v);
}

static void write_blueprint(ctx_t *ctx, plan_t *plan, VALUE klass, VALUE object, opts_t *opts);

static void write_object(ctx_t *ctx, view_plan *view, VALUE object, opts_t *opts) {
    if (UNLIKELY(!view->unique_keys || RARRAY_LEN(view->transformers) != 0)) {
        write_value(ctx, object_to_hash(ctx, view, object, opts));
        return;
    }
    enter(ctx);
    out_byte(&ctx->out, '{');
    size_t lead = 1; /* Every stored key starts with a comma, which the first one leaves out. */
#define WRITE_KEY() (out_raw(&ctx->out, f->key + lead, f->key_len - lead), lead = 0)
    for (long i = 0; i < view->count; i++) {
        field_plan *f = &view->fields[i];
        VALUE value, klass, owner = 0;
        opts_t inner;
        plan_t *plan = NULL;
        if (skip(f, object, opts)) continue;
        if (LIKELY(!is_association(f))) {
            value = extract_field(ctx, f, object, opts);
        } else if (extract_association(ctx, f, object, opts, &value)) {
            if (nested(f, object, value, opts, &inner, &klass)) plan = plan_for(klass, &owner);
            if (plan && plan->native) {
                WRITE_KEY();
                write_blueprint(ctx, plan, klass, value, &inner);
                RB_GC_GUARD(owner);
                RB_GC_GUARD(value);
                continue;
            }
            value = call_hashify(klass, value, &inner);
        }
        if (NIL_P(value) && f->exclude_if_nil) continue;
        WRITE_KEY();
        write_value(ctx, value);
    }
#undef WRITE_KEY
    out_byte(&ctx->out, '}');
    ctx->depth--;
}

static VALUE json_each(RB_BLOCK_CALL_FUNC_ARGLIST(item, data)) {
    each_t *each = (each_t *)data;
    if (!each->first) out_byte(&each->ctx->out, ',');
    each->first = 0;
    write_object(each->ctx, each->view, item, each->opts);
    return Qnil;
}

static void write_blueprint(ctx_t *ctx, plan_t *plan, VALUE klass, VALUE object, opts_t *opts) {
    view_plan *view = require_view(plan, opts->view);
    object = pre_render(ctx, object, klass, opts);
    int array = is_array(object);
    if (!array && !is_array_like(ctx, object)) {
        write_object(ctx, view, object, opts);
        return;
    }
    enter(ctx);
    out_byte(&ctx->out, '[');
    if (array) {
        for (long i = 0; i < RARRAY_LEN(object); i++) {
            if (i > 0) out_byte(&ctx->out, ',');
            write_object(ctx, view, RARRAY_AREF(object, i), opts);
        }
        RB_GC_GUARD(object);
    } else {
        each_t each = {ctx, view, opts, 1};
        rb_block_call(object, id_map, 0, NULL, json_each, (VALUE)&each);
    }
    out_byte(&ctx->out, ']');
    ctx->depth--;
}

/* ---- Ruby methods ---------------------------------------------------------------------------------------------- */

/* What render and its siblings were called with. */
typedef struct {
    VALUE object;
    VALUE root;
    VALUE meta;
    opts_t opts;
} call_t;

/* Returns false when the options aren't a plain Hash, which the Ruby implementation handles. */
static int parse(int argc, const VALUE *argv, call_t *call) {
    rb_check_arity(argc, 1, 2);
    *call = (call_t){.object = argv[0], .root = Qnil, .meta = Qnil, .opts = {.view = sym_default}};
    if (argc == 1) return 1;
    VALUE options = argv[1];
    if (!is_hash(options) || RBASIC_CLASS(options) != rb_cHash) return 0;
    if (RHASH_EMPTY_P(options)) return 1;
    VALUE view = rb_hash_aref(options, sym_view);
    if (RTEST(view)) call->opts.view = view;
    call->root = rb_hash_aref(options, sym_root);
    call->meta = rb_hash_aref(options, sym_meta);
    call->opts.render_options = options;
    return 1;
}

static int valid_root(VALUE root) { return SYMBOL_P(root) || is_string(root); }

static void check_wrapper(const call_t *call) {
    if (RTEST(call->root)) {
        if (!valid_root(call->root)) rb_exc_raise(rb_class_new_instance(0, NULL, c_invalid_root));
    } else if (RTEST(call->meta)) {
        rb_exc_raise(rb_class_new_instance(0, NULL, c_meta_requires_root));
    }
}

static VALUE root_name(VALUE root) { return SYMBOL_P(root) ? rb_sym2str(root) : root; }

static VALUE build_hash(ctx_t *ctx, VALUE klass, call_t *call) {
    VALUE body = hashify_native(ctx, klass, call->object, &call->opts);
    check_wrapper(call);
    if (!RTEST(call->root)) return body;
    VALUE wrapped = rb_hash_new();
    rb_hash_aset(wrapped, call->root, body);
    if (RTEST(call->meta)) rb_hash_aset(wrapped, sym_meta, call->meta);
    return wrapped;
}

/* True when JSON can be written directly: the stock generator, and no key that appears twice around the body. */
static int can_stream(VALUE config, const call_t *call) {
    if (rb_ivar_get(config, id_iv_generator) != c_json || rb_ivar_get(config, id_iv_method) != sym_generate) return 0;
    if (!RTEST(call->root)) return 1;
    if (!valid_root(call->root)) return 0;
    if (!RTEST(call->meta)) return 1;
    VALUE name = root_name(call->root);
    return !(RSTRING_LEN(name) == 4 && memcmp(RSTRING_PTR(name), "meta", 4) == 0);
}

/*
 * JSON written since the last garbage collection. A render allocates one object, so Ruby sees no reason to collect until
 * malloc has handed out 16 to 32 MB, and finished documents pile up until then. Asking for a minor collection sooner
 * keeps the process small. Access is serialized by the GVL.
 */
#define GARBAGE_LIMIT ((size_t)4 << 20)
static size_t written_bytes, written_gc_count;

COLD static void collect_garbage(void) {
    if (RTEST(rb_gc_disable())) return; /* The app turned collection off, so leave it off. */
    rb_gc_enable();
    VALUE keywords = rb_hash_new();
    rb_hash_aset(keywords, sym_full_mark, Qfalse);
    rb_funcallv_kw(rb_mGC, id_start, 1, &keywords, RB_PASS_KEYWORDS);
}

/* Called before a render allocates its buffer, when the caller has usually let go of the previous document. */
HOT_INLINE void limit_garbage(void) {
    if (LIKELY(written_bytes < GARBAGE_LIMIT)) return;
    if (rb_gc_count() == written_gc_count) collect_garbage();
    written_bytes = 0;
    written_gc_count = rb_gc_count();
}

static VALUE render(int argc, VALUE *argv, VALUE klass) {
    ctx_t ctx;
    call_t call;
    VALUE owner, config = configuration();
    if (!parse(argc, argv, &call)) return rb_call_super(argc, argv);
    ctx_init(&ctx, config);
    plan_t *plan = plan_for(klass, &owner);
    if (!plan->native || !can_stream(config, &call)) return send1(config, id_jsonify, build_hash(&ctx, klass, &call));

    view_plan *view = require_view(plan, call.opts.view);
    size_t count = is_array(call.object) && RARRAY_LEN(call.object) > 0 ? (size_t)RARRAY_LEN(call.object) : 1;
    limit_garbage();
    out_init(&ctx.out, view->avg_bytes * count + view->avg_bytes / 8 + 64);

    if (RTEST(call.root)) {
        enter(&ctx);
        out_byte(&ctx.out, '{');
        write_string(&ctx, root_name(call.root));
        out_byte(&ctx.out, ':');
    }
    size_t body = ctx.out.len;
    write_blueprint(&ctx, plan, klass, call.object, &call.opts);
    /* Follows the latest render, so one huge object doesn't inflate later buffers for long. */
    size_t avg = (ctx.out.len - body) / count + 2;
    view->avg_bytes = avg < (1 << 20) ? avg : (1 << 20);
    check_wrapper(&call);
    if (RTEST(call.root)) {
        if (RTEST(call.meta)) {
            OUT_LITERAL(&ctx.out, ",\"meta\":");
            write_value(&ctx, call.meta);
        }
        out_byte(&ctx.out, '}');
    }
    RB_GC_GUARD(owner);
    written_bytes += ctx.out.len;
    VALUE result = out_finish(&ctx.out);
    RB_GC_GUARD(ctx.out.string);
    return result;
}

static VALUE render_as_hash(int argc, VALUE *argv, VALUE klass) {
    ctx_t ctx;
    call_t call;
    if (!parse(argc, argv, &call)) return rb_call_super(argc, argv);
    ctx_init(&ctx, configuration());
    return build_hash(&ctx, klass, &call);
}

static VALUE render_as_json(int argc, VALUE *argv, VALUE klass) {
    ctx_t ctx;
    call_t call;
    if (!parse(argc, argv, &call)) return rb_call_super(argc, argv);
    ctx_init(&ctx, configuration());
    return send0(build_hash(&ctx, klass, &call), id_as_json);
}

/* hashify(object, view_name:, local_options:) */
static VALUE hashify(int argc, VALUE *argv, VALUE klass) {
    VALUE object, keywords, values[2], owner;
    ID names[2] = {rb_sym2id(sym_view_name), rb_sym2id(sym_local_options)};
    ctx_t ctx;
    rb_scan_args(argc, argv, "1:", &object, &keywords);
    rb_get_kwargs(NIL_P(keywords) ? rb_hash_new() : keywords, names, 2, 0, values);

    opts_t opts = {.view = values[0], .base = values[1]};
    ctx_init(&ctx, configuration());
    /* Reached through `super` when a blueprint overrides hashify, so this must not dispatch back to the override. */
    plan_t *plan = plan_for(klass, &owner);
    VALUE result = hashify_with(&ctx, plan, klass, object, &opts);
    RB_GC_GUARD(owner);
    return result;
}

RUBY_FUNC_EXPORTED void Init_blueprinter_c(void) {
#define DEFINE_ID(name, text) id_##name = rb_intern(text);
#define DEFINE_SYM(name) sym_##name = ID2SYM(rb_intern(#name));
#define DEFINE_CLASS(name, path) rb_gc_register_mark_object(c_##name = rb_path2class(path));
    IDS(DEFINE_ID)
    SYMS(DEFINE_SYM)
    CLASSES(DEFINE_CLASS)
    enc_utf8 = rb_utf8_encindex();
    enc_ascii = rb_usascii_encindex();

    rb_define_method(c_rendering, "render", render, -1);
    rb_define_method(c_rendering, "render_as_hash", render_as_hash, -1);
    rb_define_method(c_rendering, "render_as_json", render_as_json, -1);
    rb_define_method(c_rendering, "hashify", hashify, -1);
}
