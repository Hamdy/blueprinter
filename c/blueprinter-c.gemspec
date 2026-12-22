# frozen_string_literal: true

Gem::Specification.new do |s|
  s.name        = 'blueprinter-c'
  s.version     = '0.1.0'
  s.authors     = ['Procore Technologies, Inc.']
  s.homepage    = 'https://github.com/procore-oss/blueprinter'
  s.summary     = 'C renderer for Blueprinter'
  s.description = 'Replaces the render path of Blueprinter with a native extension written in C.'
  s.license     = 'MIT'

  s.files = Dir['lib/**/*.rb', 'ext/**/*.{rb,c,h}', 'README.md']
  s.extensions = ['ext/blueprinter_c/extconf.rb']

  # Plans are read from ViewCollection and Field, which are private to Blueprinter, so new minors need checking first.
  s.add_dependency 'blueprinter', '~> 1.3.0'

  s.required_ruby_version = '>= 3.1'
  s.metadata['rubygems_mfa_required'] = 'true'
end
