# frozen_string_literal: true

require 'mkmf'

abort 'blueprinter-c needs CRuby.' unless RUBY_ENGINE == 'ruby'

append_cflags(%w[-O3 -std=gnu11 -Wno-declaration-after-statement])
create_makefile('blueprinter_c/blueprinter_c')
