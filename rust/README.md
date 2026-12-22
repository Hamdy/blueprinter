# blueprinter-rs

Blueprinter's render path, written in Rust. Blueprints, configuration, extensions, and transformers stay as they are.

```ruby
require 'blueprinter_rs' # instead of 'blueprinter'

UserBlueprint.render(user, view: :extended)
```

## What runs where

| Part | Language |
| --- | --- |
| Field lists, conditions, defaults, associations, root and meta, Hash building, JSON encoding | Rust |
| `field`, `view`, `association` and the rest of the DSL, `reflections`, view compilation | Ruby (Blueprinter itself), at boot or on the first render |
| Your code: model methods, field blocks, procs, extractors, transformers, extensions | Ruby, called from Rust |

`render` writes JSON straight into the String it returns, with no intermediate Hash. It still builds Hashes for a view
with transformers, for a blueprint that overrides `hashify`, and for a custom `config.generator`.

## Build and test

Needs CRuby 3.1 or newer, a Rust toolchain, and libclang.

```sh
cd rust
bundle exec rake compile   # build into lib/
bundle exec rake spec      # parity specs, then Blueprinter's own specs against Rust
bundle exec rake bench     # Ruby and Rust side by side
```

## Differences from the Ruby renderer

- Floats print as `Float#to_s` does between 0.0001 and 1e15. Newer json versions print about 1 in 500 random floats with a
  different last digit; both texts parse to the same number.
- `render` reads values and writes JSON in one pass, so an object changed by a later field no longer affects earlier ones.
- Whether a class has its own `to_json` is remembered the first time one of its objects is rendered.
- Options that aren't a plain `Hash` use the Ruby implementation.
