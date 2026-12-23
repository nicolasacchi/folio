require "rails_helper"

# The shape check itself: a null passes only where the contract allows one.
RSpec.describe "catalog contract shape check" do
  let(:book) { catalog_fixture("book-none") }

  it "accepts the fixture itself" do
    expect(shape_problems(book, book)).to eq([])
  end

  it "accepts a null in a nullable field" do
    expect(shape_problems(book.merge("meta" => nil), book)).to eq([])
  end

  %w[by blurb delivery device links].each do |field|
    it "rejects a null #{field}" do
      expect(shape_problems(book.merge(field => nil), book)).not_to eq([])
    end
  end

  it "rejects a null list of rows and a null sub" do
    list = catalog_fixture("list-books")

    expect(shape_problems(list.merge("rows" => nil), list)).not_to eq([])
    rows = list["rows"].each_with_index.map { |row, i| i.zero? ? row.merge("sub" => nil) : row }
    expect(shape_problems(list.merge("rows" => rows), list)).not_to eq([])
  end
end
