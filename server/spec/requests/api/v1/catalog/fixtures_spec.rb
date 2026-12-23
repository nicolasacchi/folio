require "rails_helper"

# The catalog contract is the JSON in spec/fixtures/files/catalog_api, a copy
# (never edited here) of the directory kindled tests against. Both pull
# requests pin the digest of SHA256SUMS.
RSpec.describe "Catalog contract fixtures" do
  it "is the contract both sides pin" do
    expect(Digest::SHA256.file(catalog_fixture_dir.join("SHA256SUMS")).hexdigest).to eq(catalog_contract_sha256)
  end

  it "has every file in SHA256SUMS with its digest, and no other json" do
    listed = catalog_fixture_dir.join("SHA256SUMS").read.lines.to_h { |line| line.strip.split(/\s+/, 2).reverse }

    expect(listed.keys.sort).to eq(catalog_fixture_dir.glob("*.json").map { |path| path.basename.to_s }.sort)
    listed.each do |name, digest|
      expect(Digest::SHA256.file(catalog_fixture_dir.join(name)).hexdigest).to eq(digest), "#{name} was edited"
    end
  end

  it "parses as JSON, every one" do
    catalog_fixture_names.each { |name| expect { catalog_fixture(name) }.not_to raise_error }
  end

  describe "the shape comparison" do
    it "accepts a same-shaped answer and names a different one" do
      expected = { "a" => 1, "b" => [ { "c" => "x" } ], "d" => nil }

      expect(shape_problems({ "a" => 7, "b" => [ { "c" => "y" }, { "c" => "z" } ], "d" => { "e" => 1 } }, expected)).to be_empty
      expect(shape_problems({ "a" => "7", "b" => [], "d" => nil }, expected)).to eq([ "$.a: string != integer" ])
      expect(shape_problems({ "a" => 1, "b" => [ { "c" => "x", "extra" => 1 } ], "d" => nil }, expected).first)
        .to include("$.b[0]: keys")
    end
  end
end
