# Helpers for the Kindle catalog specs: the shared contract fixtures (a
# byte-for-byte copy of the directory kindled tests against) and the shape
# comparison "same key set, recursively, and same JSON types".
module CatalogApiHelpers
  FIXTURE_DIR = Rails.root.join("spec", "fixtures", "files", "catalog_api")

  # SHA-256 of SHA256SUMS: the identity of the contract both pull requests pin.
  CONTRACT_SHA256 = "f5ae90c29f6eb9b8c22e1ae5b0b75af5abf15225e66d55d35e829281b83e1349".freeze

  def catalog_fixture_dir = FIXTURE_DIR

  def catalog_contract_sha256 = CONTRACT_SHA256

  def catalog_fixture(name)
    FIXTURE_DIR.join("#{name}.json").read.then { |text| JSON.parse(text) }
  end

  def catalog_fixture_names
    FIXTURE_DIR.glob("*.json").map { |path| path.basename(".json").to_s }.sort
  end

  # The fields the fixture README marks as nullable. A null anywhere else is
  # a departure: kindled reads the others as non-optional and rejects a null.
  NULLABLE_KEYS = %w[meta up more snippet empty size_bytes cover reason since removals quote note source book where
                     when who k reader].freeze

  # Where an answer departs from a fixture: a different key set anywhere, or a
  # different JSON type where both sides have a value. A null answer
  # matches only a nullable field (NULLABLE_KEYS), a null in the fixture
  # matches anything (it shows one case of a nullable field); list elements
  # are compared with the fixture's element at the same position, else its
  # first.
  def shape_problems(actual, expected, path = "$", key = nil)
    return [] if expected.nil?
    return (NULLABLE_KEYS.include?(key) ? [] : [ "#{path}: null where the fixture has #{json_type(expected)}" ]) if actual.nil?

    if expected.is_a?(Hash)
      return [ "#{path}: expected an object, got #{json_type(actual)}" ] unless actual.is_a?(Hash)

      problems = []
      problems << "#{path}: keys #{actual.keys.sort} != #{expected.keys.sort}" unless actual.keys.sort == expected.keys.sort
      (actual.keys & expected.keys).each { |key| problems.concat(shape_problems(actual[key], expected[key], "#{path}.#{key}", key)) }
      problems
    elsif expected.is_a?(Array)
      return [ "#{path}: expected a list, got #{json_type(actual)}" ] unless actual.is_a?(Array)

      actual.each_with_index.flat_map do |element, index|
        sample = index < expected.size ? expected[index] : expected.first
        sample.nil? ? [] : shape_problems(element, sample, "#{path}[#{index}]", key)
      end
    elsif json_type(actual) != json_type(expected)
      [ "#{path}: #{json_type(actual)} != #{json_type(expected)}" ]
    else
      []
    end
  end

  def json_type(value)
    case value
    when true, false then "boolean"
    when Integer then "integer"
    when Float then "number"
    when String then "string"
    when Array then "list"
    when Hash then "object"
    else "null"
    end
  end

  def have_shape_of(name)
    expected = catalog_fixture(name)
    satisfy("have the shape of fixture #{name}") do |actual|
      problems = shape_problems(actual, expected)
      raise RSpec::Expectations::ExpectationNotMetError, "shape differs from #{name}:\n#{problems.join("\n")}" if problems.any?

      true
    end
  end
end

RSpec.configure do |config|
  config.include CatalogApiHelpers
end
