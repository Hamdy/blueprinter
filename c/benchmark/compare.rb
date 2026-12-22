# frozen_string_literal: true

# Compares the C renderer with the Ruby one, and with the Rust one when RUST_LIB points at its compiled lib directory:
# renders per second, objects allocated per render, and growth in peak process memory. Every measurement runs in its own
# process, with the same Ruby flags for every side.
#
#   bundle exec ruby c/benchmark/compare.rb          # YJIT off
#   RUBYOPT=--yjit bundle exec ruby c/benchmark/compare.rb
#   RUST_LIB=path/to/rust/lib bundle exec ruby c/benchmark/compare.rb

require 'json'
require 'open3'
require 'rbconfig'

ROOT = File.expand_path('../..', __dir__)
LIBRARIES = { 'ruby' => 'blueprinter', 'rust' => 'blueprinter_rs', 'c' => 'blueprinter_c' }.freeze
IMPLEMENTATIONS = (ENV['RUST_LIB'] ? %w[ruby rust c] : %w[ruby c]).freeze
ROUNDS = 3

def define_scenarios
  user = Struct.new(:id, :first_name, :last_name, :email, :age, :score, :active, :created_at, :vehicles)
  vehicle = Struct.new(:id, :make, :model, :miles)
  vehicles = ->(n) { Array.new(5) { |i| vehicle.new(i, 'Rivian', "R1#{n}", 1000 * i) } }
  users = lambda do |count|
    Array.new(count) do |n|
      user.new(n, "First#{n}", "Last#{n}", "user#{n}@example.com", 30, n * 1.5, true, Time.at(n).utc, vehicles[n])
    end
  end

  vehicle_blueprint = Class.new(Blueprinter::Base) do
    identifier :id
    fields :make, :model, :miles
  end
  flat = Class.new(Blueprinter::Base) do
    identifier :id
    fields :first_name, :last_name, :email, :age, :score, :active
  end
  nested = Class.new(flat) { association :vehicles, blueprint: vehicle_blueprint }
  logic = Class.new(Blueprinter::Base) do
    identifier :id
    field(:full_name) { |u| "#{u.first_name} #{u.last_name}" }
    field(:scoped) { |u, options| options[:admin] ? u.email : nil }
    field :age, if: ->(_name, u, _options) { u.active }
    field :created_at, datetime_format: '%Y-%m-%d'
  end

  floats = Struct.new(:a, :b, :c)
  float_blueprint = Class.new(Blueprinter::Base) { fields :a, :b, :c }
  random = Random.new(1)
  long_floats = Array.new(1000) { floats.new(random.rand, random.rand * 100, random.rand * 10_000) }

  {
    'flat x1' => [flat, users[1].first, {}],
    'flat x1000' => [flat, users[1000], {}],
    'nested x100 (5 each)' => [nested, users[100], {}],
    'blocks and conditions x100' => [logic, users[100], { admin: true }],
    'Hash input x1000' => [flat, users[1000].map(&:to_h), {}],
    'long floats x1000' => [float_blueprint, long_floats, {}],
    'nested x20000' => [nested, users[20_000], {}]
  }
end

def ips(seconds)
  GC.start
  count = 0
  start = Process.clock_gettime(Process::CLOCK_MONOTONIC)
  while (elapsed = Process.clock_gettime(Process::CLOCK_MONOTONIC) - start) < seconds
    yield
    count += 1
  end
  count / elapsed
end

def allocations
  yield
  GC.start
  GC.disable
  before = GC.stat(:total_allocated_objects)
  yield
  GC.stat(:total_allocated_objects) - before
ensure
  GC.enable
end

def peak_mb
  File.foreach('/proc/self/status') { |l| return l[/\d+/].to_i / 1024.0 if l.start_with?('VmHWM') }
rescue Errno::ENOENT
  require 'fiddle'
  usage = Fiddle::Pointer.malloc(256, Fiddle::RUBY_FREE)
  Fiddle::Function.new(Fiddle.dlopen(nil)['getrusage'], [Fiddle::TYPE_INT, Fiddle::TYPE_VOIDP], Fiddle::TYPE_INT).call(0, usage)
  usage[32, 8].unpack1('q') / 1048576.0 # ru_maxrss, in bytes on macOS
end

def child(implementation, name)
  $LOAD_PATH.unshift("#{ROOT}/lib", "#{ROOT}/c/lib", *ENV.fetch('RUST_LIB', nil))
  require LIBRARIES.fetch(implementation)
  blueprint, object, options = define_scenarios.fetch(name)
  GC.start
  base = peak_mb
  5.times { blueprint.render(object, options) }
  peak = peak_mb - base
  ips(0.5) { blueprint.render(object, options) }
  rates = Array.new(3) { ips(1) { blueprint.render(object, options) } }
  puts JSON.generate(
    ips: rates.max, objects: allocations { blueprint.render(object, options) }, peak:,
    digest: blueprint.render(object, options).hash.then { require 'digest' and Digest::MD5.hexdigest(blueprint.render(object, options)) }
  )
end

def measure(implementation, name)
  out, status = Open3.capture2(RbConfig.ruby, __FILE__, implementation, name)
  abort "#{implementation} failed on #{name}" unless status.success?
  JSON.parse(out, symbolize_names: true)
end

# Rounds alternate between implementations, so a slow spell on the machine doesn't count against only one of them.
def best_of_rounds(name)
  rounds = Array.new(ROUNDS) { IMPLEMENTATIONS.map { |implementation| measure(implementation, name) } }
  rounds.transpose.map { |runs| runs.max_by { |run| run[:ips] } }
end

def parent
  require 'blueprinter'
  puts "Ruby #{RUBY_VERSION}, YJIT #{defined?(RubyVM::YJIT) && RubyVM::YJIT.enabled? ? 'on' : 'off'}, json #{JSON::VERSION}"
  puts format('%-28s %-5s %12s %8s %9s %9s', 'scenario', '', 'renders/s', 'faster', 'objects', 'peak +MB')
  define_scenarios.each_key do |name|
    results = best_of_rounds(name)
    differing = IMPLEMENTATIONS.zip(results).reject { |_, result| result[:digest] == results[0][:digest] }.map(&:first)
    # Expected for long floats only: see "Differences from the Ruby renderer" in the README.
    puts "#{name}: text differs from ruby for #{differing.join(', ')}" if differing.any?
    IMPLEMENTATIONS.zip(results) do |implementation, result|
      puts format('%-28s %-5s %12.1f %7.1fx %9d %9.1f', name, implementation, result[:ips],
                  result[:ips] / results[0][:ips], result[:objects], result[:peak])
    end
  end
end

$LOAD_PATH.unshift("#{ROOT}/lib")
ARGV.empty? ? parent : child(*ARGV)
