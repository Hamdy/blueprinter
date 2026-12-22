# frozen_string_literal: true

require 'json'
require 'blueprinter'
require 'blueprinter/base'
require 'blueprinter/configuration' # also loads the extractors

# Renders Blueprinter blueprints in Rust. Requiring this file is all it takes: blueprints, configuration, and
# extensions keep working as documented by Blueprinter.
module BlueprinterRs
  # Holds the native `render`, `render_as_hash`, `render_as_json`, and `hashify`.
  module Rendering; end

  # The module that gives every object its default `to_json`, which moved between json versions.
  JSON_OBJECT_METHODS =
    if defined?(JSON::GeneratorMethods)
      JSON::GeneratorMethods
    else
      JSON::Ext::Generator::GeneratorMethods::Object
    end
  private_constant :JSON_OBJECT_METHODS

  # Subclasses of these are written as their contents, not as their `to_s`.
  JSON_CONTAINERS = [Hash, Array, String].freeze
  private_constant :JSON_CONTAINERS

  @plain_to_json = {}.compare_by_identity

  class << self
    # Whether instances of a class are written to JSON as their `to_s`, because neither the class nor the app defines a
    # `to_json` for them. Called by the renderer.
    #
    # @api private
    def plain_to_json?(klass)
      @plain_to_json.fetch(klass) do
        # Singleton and anonymous classes are not remembered, which would keep them alive.
        result = json_object_method?(klass)
        klass.name ? @plain_to_json[klass] = result : result
      end
    end

    private

    def json_object_method?(klass)
      return false if JSON_CONTAINERS.any? { |container| klass <= container }

      to_json_owner(klass.instance_method(:to_json)) == JSON_OBJECT_METHODS
    rescue NameError
      false
    end

    # ActiveSupport puts its own `to_json` in front of the json gem's, and steps aside for `JSON.generate`.
    def to_json_owner(method)
      return method.owner unless defined?(ActiveSupport::ToJsonWithActiveSupportEncoder)

      method = method.super_method while method && method.owner == ActiveSupport::ToJsonWithActiveSupportEncoder
      method&.owner
    end
  end
end

require 'blueprinter_rs/blueprinter_rs'

Blueprinter::Base.singleton_class.prepend(BlueprinterRs::Rendering)
