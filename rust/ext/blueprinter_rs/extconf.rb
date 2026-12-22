# frozen_string_literal: true

# Writes a Makefile that hands the build to cargo, so installing the gem needs a Rust toolchain but no extra gems.

require 'mkmf'

abort 'blueprinter-rs needs CRuby.' unless RUBY_ENGINE == 'ruby'
abort 'blueprinter-rs needs a Rust toolchain (https://rustup.rs).' unless find_executable('cargo')

library = "libblueprinter_rs.#{RbConfig::CONFIG['SOEXT']}"
extension = "blueprinter_rs.#{RbConfig::CONFIG['DLEXT']}"

File.write('Makefile', <<~MAKEFILE)
  sitearchdir = #{RbConfig::CONFIG['sitearchdir']}
  export RUBY = #{RbConfig.ruby}

  all: #{extension}

  #{extension}: FORCE
  \tcargo build --release --locked --manifest-path "#{__dir__}/Cargo.toml" --target-dir target
  \tcp "target/release/#{library}" "#{extension}"

  install: #{extension}
  \tmkdir -p "$(DESTDIR)$(sitearchdir)/blueprinter_rs"
  \tcp "#{extension}" "$(DESTDIR)$(sitearchdir)/blueprinter_rs/"
  \trm -rf target

  clean:
  \trm -rf target "#{extension}"

  distclean: clean

  FORCE:

  .PHONY: all install clean distclean FORCE
MAKEFILE
