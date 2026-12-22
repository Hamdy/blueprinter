# frozen_string_literal: true

Gem::Specification.new do |s|
  s.name        = 'blueprinter-rs'
  s.version     = '0.1.0'
  s.authors     = ['Procore Technologies, Inc.']
  s.homepage    = 'https://github.com/procore-oss/blueprinter'
  s.summary     = 'Rust renderer for Blueprinter'
  s.description = 'Replaces the render path of Blueprinter with a native extension written in Rust.'
  s.license     = 'MIT'

  s.files = Dir['lib/**/*.rb', 'ext/**/*.{rb,rs}', 'ext/**/Cargo.{toml,lock}', 'README.md'].reject do |file|
    file.include?('/target/')
  end
  s.extensions = ['ext/blueprinter_rs/extconf.rb']

  # Plans are read from ViewCollection and Field, which are private to Blueprinter, so new minors need checking first.
  s.add_dependency 'blueprinter', '~> 1.3.0'

  s.required_ruby_version = '>= 3.1'
  s.metadata['rubygems_mfa_required'] = 'true'
end
