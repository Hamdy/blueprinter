# frozen_string_literal: true

require 'bigdecimal'
require 'date'
require 'ostruct'
require 'set'
require 'blueprinter_c'

# Every example renders the same input with both implementations and expects the same result, or the same error.
RSpec.describe BlueprinterC do
  ruby_methods = %i[render render_as_hash hashify].to_h do |name|
    [name, Blueprinter::Rendering.instance_method(name)]
  end

  # Switches every blueprint, nested ones included, to the Ruby implementation while the block runs.
  define_method(:with_ruby) do |&block|
    native = ruby_methods.keys.to_h { |name| [name, BlueprinterC::Rendering.instance_method(name)] }
    swap(ruby_methods)
    block.call
  ensure
    swap(native)
  end

  def swap(methods)
    methods.each do |name, method|
      BlueprinterC::Rendering.send(:remove_method, name)
      BlueprinterC::Rendering.define_method(name, method)
    end
  end

  def outcome
    yield
  rescue StandardError, SystemStackError => e
    [e.class, e.message]
  end

  # Takes a block so that each implementation gets its own objects and counters.
  def expect_same(blueprint, options = {}, &object)
    %i[render render_as_hash].each do |method|
      native = outcome { blueprint.public_send(method, object.call, options.dup) }
      ruby = with_ruby { outcome { blueprint.public_send(method, object.call, options.dup) } }
      expect(native).to eq(ruby), "#{method}\n  native: #{native.inspect}\n  ruby: #{ruby.inspect}"
      expect(native.encoding).to eq(ruby.encoding) if native.is_a?(String)
    end
  end

  def blueprint(parent = Blueprinter::Base, &block)
    Class.new(parent, &block)
  end

  before { Blueprinter.reset_configuration! }
  after { Blueprinter.reset_configuration! }

  it 'is the implementation behind Base' do
    expect(Blueprinter::Base.method(:render).owner).to eq(BlueprinterC::Rendering)
    expect(Blueprinter::Base.method(:render).source_location).to be_nil
  end

  describe 'JSON values' do
    let(:value_blueprint) { blueprint { field :v } }

    custom = Class.new { def to_json(*args) = { custom: 1 }.to_json(*args) }
    stub_const = Class.new { def to_s = 'plain "to_s"' }

    {
      'nil' => nil, 'true' => true, 'false' => false, 'zero' => 0, 'negative' => -42,
      'fixnum max' => (2**62) - 1, 'bignum' => 2**80, 'negative bignum' => -(2**80),
      'symbol' => :sym, 'dynamic symbol' => :"with \"quotes\"", 'rational' => Rational(1, 3),
      'decimal' => BigDecimal('12.50'), 'date' => Date.new(2024, 2, 29), 'time' => Time.at(0).utc,
      'set' => Set[1, 2], 'nested' => { a: [1, { 'b' => nil }], 2 => 'two', nil => 1.5 }, 'empty' => [[], {}],
      'custom to_json' => custom.new, 'colliding keys' => { a: 1, 'a' => 2 },
      'hash subclass' => Class.new(Hash).new.merge(a: [1]), 'array subclass' => Class.new(Array).new([1, 'a']),
      'integer keys' => [{ 1 => 2 }, { a: { 2 => 'x' } }], 'plain object' => stub_const.new, 'struct' => Struct.new(:a).new(1).to_a,
      'infinity' => Float::INFINITY, 'nan' => Float::NAN,
      'binary string' => "\xFF".b, 'invalid utf-8' => "ab\xFFcd", 'latin-1' => 'é'.encode('ISO-8859-1'),
      'utf-16' => 'hé'.encode('UTF-16LE'), 'ascii' => 'abc'.encode('US-ASCII'), 'string subclass' => Class.new(String).new('x')
    }.each do |name, value|
      it("matches for #{name}") { expect_same(value_blueprint) { { v: value } } }
    end

    it 'matches for floats of every size' do
      random = Random.new(1)
      floats = [0.0, -0.0, 1e-4, 9.999e-5, 1e14, 1e15, 999_999_999_999_999.9, 1e16, 5e-324, Float::MAX, 0.1 + 0.2]
      floats += Array.new(3000) { (random.rand - 0.5) * (10.0**random.rand(-20..25)) }
      floats += Array.new(3000) { [random.bytes(8)].first.unpack1('D') }.select(&:finite?)
      floats += Array.new(1000) { random.rand(-10**15..10**15).to_f }
      # The json gem's own printer sometimes emits a longer or different last digit for the same double, so this compares
      # values, and the text against Float#to_s, which older json versions print.
      expect(JSON.parse(value_blueprint.render({ v: floats }))['v']).to eq(floats)
      plain = floats.select { |f| f.zero? || (1e-4..1e14).cover?(f.abs) }
      expect(value_blueprint.render({ v: plain })).to eq("{\"v\":[#{plain.join(',')}]}")
    end

    it 'escapes every byte at every position' do
      specials = (0..0x7f).map(&:chr) + ['é', '日', '🎉', "\u2028"]
      strings = specials.flat_map { |c| [0, 1, 7, 8, 9, 15, 16, 17, 31, 40].map { |n| "#{'a' * n}#{c}#{'b' * (n % 13)}" } }
      strings += ['"' * 500, "\u0001" * 500, 'x' * 100_000, "#{'é"' * 3000}end"]
      expect_same(value_blueprint) { { v: strings } }
    end

    it 'matches for unusual output names' do
      odd = blueprint do
        field :v, name: :"we\"ird\n"
        field :w, name: 'string'
        field :x, name: :"é"
      end
      expect_same(odd) { { v: 1, w: 2, x: 3 } }
    end

    it 'raises the same error for circular values' do
      loop_array = []
      loop_array << loop_array
      native = outcome { value_blueprint.render({ v: loop_array }) }
      ruby = with_ruby { outcome { value_blueprint.render({ v: loop_array }) } }
      expect(native).to eq(ruby)
    end
  end

  describe 'extraction' do
    it 'matches for blocks of every shape' do
      shapes = blueprint do
        field(:a) { |o| o[:n] }
        field(:b) { |o, options| [o[:n], options] }
        field(:c) { |o, **options| [o[:n], options] }
        field(:d) { |o, flag: 1, **| [o[:n], flag] }
        field(:e) { |_o, view:, flag:| [view, flag] }
        field(:f, &:size)
        field(:g) { |*args| args.size }
        field(:h) { 1 }
        field(:i) { _1[:n] }
        field(:j) { |o, _x = 5| o[:n] }
        field(:k, &->(o, **options) { [o[:n], options] })
      end
      expect_same(shapes, flag: true) { { n: 1 } }
      expect_same(shapes, flag: true) { [{ n: 1 }, { n: 2 }] }
      expect_same(shapes) { { n: 1 } }
    end

    it 'does not let a block change its siblings\' options' do
      leaky = blueprint do
        field(:a) { |_o, options| options[:x] = 1 }
        field(:b) { |_o, options| options }
      end
      expect_same(leaky, y: 1) { { n: 1 } }
    end

    it 'passes Array objects to destructuring blocks the same way' do
      wrapper = Class.new(Blueprinter::Extension) { def pre_render(object, *) = object.is_a?(Hash) ? [[1, 2]] : object }
      Blueprinter.configure { |c| c.extensions = [wrapper.new] }
      arrays = blueprint do
        field(:a) { |o| o }
        field(:b) { |o,| o } # rubocop:disable Style/TrailingCommaInBlockArgs
      end
      expect_same(arrays) { {} }
    end

    it 'matches for conditions, defaults, and nil handling' do
      rules = blueprint do
        field :a, if: ->(_name, o, _options) { o[:n] == 1 }
        field :b, unless: ->(name, _o, options) { options[name] }
        field(:c, if: proc { |_name, o| o[:n] == 2 }) { 'c' }
        field :d, default: 'dflt'
        field :e, exclude_if_nil: true
        field :f, default_if: Blueprinter::EMPTY_STRING, default: 'was empty'
        field :g, default_if: Blueprinter::EMPTY_COLLECTION, default: 'no items'
        field :h, default_if: Blueprinter::EMPTY_HASH, default: 'no pairs'
        field :i, default_if: 'unknown', default: 'never'
        field :j, exclude_if_nil: true, default: nil
      end
      expect_same(rules, b: true) { [{ n: 1, a: 1, b: 2 }, { n: 2, f: '', g: [], h: {} }, { n: 3, f: :x, g: {}, h: [] }] }
      Blueprinter.configure { |c| c.field_default = 'global' }
      expect_same(rules) { { n: 1 } }
    end

    it 'raises the same errors' do
      expect_same(blueprint { field :missing }) { Object.new }
      expect_same(blueprint { field :a, if: 'text' }) { { a: 1 } }
      expect_same(blueprint { field :a, datetime_format: '%Y' }) { { a: 'x' } }
      expect_same(blueprint { field :a, datetime_format: 5 }) { { a: Time.at(0) } }
      expect_same(blueprint { field(:a) { raise ArgumentError, 'boom' } }) { [{}] }
      expect_same(blueprint { field :a }, view: :nope) { { a: 1 } }
      expect_same(blueprint { field :a }, meta: 1) { { a: 1 } }
      expect_same(blueprint { field :a }, root: 5) { { a: 1 } }
      expect_same(blueprint { field :puts }) { Object.new } # private methods stay private
    end

    it 'matches for date formats' do
      dates = blueprint do
        field :a, datetime_format: '%Y-%m-%d'
        field :b, datetime_format: ->(t) { t.year }
        field :c
      end
      object = { a: Time.at(0).utc, b: Date.new(2020, 1, 1), c: Time.at(9).utc }
      expect_same(dates) { object }
      Blueprinter.configure { |c| c.datetime_format = '%s' }
      expect_same(dates) { object.merge(c: 'not a date') }
      expect_same(dates) { object }
    end

    it 'matches for custom extractors' do
      custom = Class.new(Blueprinter::Extractor) { def extract(name, _o, local, options) = [name, local, options.keys] }
      auto = Class.new(Blueprinter::AutoExtractor) do
        def extract(name, object, local, options = {}) = [super, options.keys - [:block]].first
      end
      child = blueprint { field :id }
      expect_same(blueprint { field :a, extractor: custom, x: 1 }, y: 2) { { a: 1 } }
      Blueprinter.configure { |c| c.extractor_default = auto }
      parent = blueprint do
        field :a
        association :kids, blueprint: child, default: 'none'
      end
      expect_same(parent) { [{ a: 1, kids: [{ id: 1 }] }, { a: 1 }] }
    end

    it 'keeps the last of two fields with the same output name' do
      expect_same(blueprint { identifier(:id) and field(:other, name: :id) }) { { id: 1, other: 2 } }
      expect_same(blueprint { identifier(:id) and field(:other, name: 'id') }) { { id: 1, other: 2 } }
    end
  end

  describe 'associations' do
    child_a = Class.new(Blueprinter::Base) do
      identifier :id
      field(:seen) { |_o, **options| options }
      view(:full) { field :name }
    end
    child_b = Class.new(Blueprinter::Base) { field(:b) { 'b' } }

    it 'matches for options, views, procs, defaults, and blocks' do
      parent = blueprint do
        association :one, blueprint: child_a
        association :many, blueprint: child_a, view: :full, options: { extra: 1 }
        association :dynamic, blueprint: child_a, options: ->(o) { { owner: o[:n] } }
        association :picked, blueprint: ->(v) { v[:b] ? child_b : child_a }
        association :missing, blueprint: child_a, default: { none: true }
        association :gone, blueprint: child_a, exclude_if_nil: true
        association(:blocky, blueprint: child_a) { |o, options| [{ id: options[:q] }, o[:one]] }
        association :empty, blueprint: child_a, default_if: Blueprinter::EMPTY_COLLECTION, default: 'empty'
      end
      kid = { id: 1, name: 'k' }
      objects = -> { Array.new(3) { |n| { n:, one: kid, many: [kid, kid], dynamic: kid, picked: { b: n == 1 }, empty: [] } } }
      expect_same(parent, q: 9, &objects)
      expect_same(parent, q: 9, root: :data, meta: { page: 1 }, &objects)
      Blueprinter.configure { |c| c.association_default = 'global' }
      expect_same(parent, &objects)
    end

    it 'calls an overridden hashify' do
      loud = blueprint(child_a) do
        def self.hashify(object, view_name:, local_options:) = super.merge(loud: [view_name, local_options.keys])
      end
      expect_same(loud, x: 1) { { id: 1 } }
      expect_same(blueprint { association :kid, blueprint: loud }, x: 1) { { kid: { id: 1 } } }
    end

    it 'runs extensions for every blueprint, in order, with the same arguments' do
      log = []
      recorder = Class.new(Blueprinter::Extension) do
        define_method(:pre_render) do |object, blueprint, view, options|
          log << [blueprint, view, options.dup]
          options[:touched] = true
          object.is_a?(Hash) ? object.merge(id: "x#{object[:id]}") : object
        end
      end
      Blueprinter.configure { |c| c.extensions << recorder.new << recorder.new }
      parent = blueprint do
        identifier :id
        association :kid, blueprint: child_a
      end
      parent.render({ id: 1, kid: { id: 2 } }, z: 1)
      native = log.dup
      log.clear
      with_ruby { parent.render({ id: 1, kid: { id: 2 } }, z: 1) }
      expect(native).to eq(log)
      expect_same(parent, z: 1) { { id: 1, kid: { id: 2 } } }
    end

    it 'runs transformers' do
      upcase = Class.new(Blueprinter::Transformer) do
        def transform(hash, object, options)
          hash.transform_keys!(&:upcase)
          hash[:extra] = [object.keys, options]
        end
      end
      child = blueprint(child_a) { transform upcase }
      expect_same(blueprint { association :kid, blueprint: child }, o: 1) { { kid: [{ id: 1 }] } }
      Blueprinter.configure { |c| c.default_transformers = [upcase] }
      expect_same(blueprint { field :a }) { { a: 1 } }
    end

    it 'matches for array-like classes' do
      Blueprinter.configure { |c| c.custom_array_like_classes = [Set] }
      expect_same(child_a) { Set[{ id: 1 }, { id: 2 }] }
      expect_same(child_a) { Set[] }
      expect_same(child_a) { [] }
    end

    it 'fails cleanly on circular objects' do
      node = { id: 1 }
      node[:self] = node
      circular = blueprint { field :id }
      circular.association :self, blueprint: circular
      expect { circular.render(node) }.to raise_error(JSON::NestingError)
      expect { circular.render_as_hash(node) }.to raise_error(SystemStackError)
      expect { Thread.new { circular.render_as_hash(node) }.tap { |t| t.report_on_exception = false }.join }
        .to raise_error(SystemStackError)
      expect(circular.render({ id: 1 })).to eq('{"id":1,"self":null}')
    end
  end

  describe 'options and configuration' do
    let(:simple) { blueprint { field :a } }

    it 'matches for root and meta' do
      [{ root: :r }, { root: 'r"' }, { root: :r, meta: [1] }, { root: :meta, meta: 1 }, { root: 'meta', meta: 1 },
       { root: false }, { root: :r, meta: false }, {}].each { |options| expect_same(simple, options) { { a: 1 } } }
    end

    it 'does not modify the caller\'s options' do
      options = { view: :default, root: :r, meta: 1, x: 1 }.freeze
      blueprint { field(:a) { |_o, **o| o } }.render({}, options)
      expect(options.keys).to eq(%i[view root meta x])
    end

    it 'uses a configured generator' do
      Blueprinter.configure do |c|
        c.generator = Class.new { def self.dump(hash) = "dumped #{hash}" }
        c.method = :dump
      end
      expect_same(simple) { { a: 1 } }
    end

    it 'sees views and fields added after the first render' do
      simple.render({ a: 1 })
      simple.view(:late) { simple.field :b }
      expect_same(simple, view: :late) { { a: 1, b: 2 } }
    end

    it 'matches for views wider than the stack buffer' do
      names = Array.new(80) { |i| :"f#{i}" }
      expect_same(blueprint { fields(*names) }) { names.to_h { |n| [n, n.to_s] } }
    end
  end

  describe 'memory safety' do
    it 'survives constant garbage collection, compaction, and exceptions' do
      child = blueprint { field(:s) { |o| "child #{o[:id]}" * 3 } }
      parent = blueprint do
        field(:s) { |o, **options| "#{o[:id]} #{options[:tag]}" }
        field(:boom) { |o| raise 'boom' if o[:id] == 7 }
        association :kids, blueprint: child, options: ->(o) { { tag: "t#{o[:id]}" } }
      end
      object = ->(id) { { id:, kids: Array.new(5) { |i| { id: i } } } }
      expected = with_ruby { [parent.render(object[1], tag: 'x'), parent.render_as_hash(object[1], tag: 'x')] }
      GC.stress = true
      begin
        3.times do
          expect(parent.render(object[1], tag: 'x') == expected[0]).to be(true)
          expect(parent.render_as_hash(object[1], tag: 'x') == expected[1]).to be(true)
          expect { parent.render(object[7]) }.to raise_error('boom')
        end
      ensure
        GC.stress = false
      end
      if GC.respond_to?(:verify_compaction_references) && GC.respond_to?(:compact)
        GC.compact
        expect(parent.render(object[1], tag: 'x')).to eq(expected[0])
      end
    end

    it 'renders from several threads and from inside a field block' do
      inner = blueprint { field(:v) { |o| Thread.pass || o[:v] } }
      outer = blueprint { field(:json) { |o| inner.render(o) } }
      results = Array.new(8) { |n| Thread.new { Array.new(200) { outer.render({ v: n }) }.uniq } }.map(&:value)
      expect(results).to eq(Array.new(8) { |n| [{ json: "{\"v\":#{n}}" }.to_json] })
    end

    it 'collects finished documents before they pile up, unless the app disabled collection' do
      big = blueprint { field(:a) { |o| o[:a] } }
      object = { a: 'y' * 100_000 }
      runs = lambda do
        before = GC.count
        200.times { big.render(object) }
        GC.count - before
      end
      GC.start
      expect(runs.call).to be_between(3, 20)
      GC.disable
      begin
        expect(runs.call).to eq(0)
        expect(GC.disable).to be(true)
      ensure
        GC.enable
      end
    end

    it 'does not leak when rendering or raising' do
      failing = blueprint { field(:a) { |o| o[:a] || raise('x') } }
      rss = -> { Integer(`ps -o rss= -p #{Process.pid}`) }
      begin
        rss.call
      rescue SystemCallError
        skip 'ps is not available here'
      end
      run = lambda do
        20_000.times { failing.render({ a: 'y' * 2000 }) }
        20_000.times { failing.render({}) rescue nil } # rubocop:disable Style/RescueModifier
        GC.start
        rss.call
      end
      run.call
      before = run.call
      expect(run.call - before).to be < 20_000
    end
  end
end
