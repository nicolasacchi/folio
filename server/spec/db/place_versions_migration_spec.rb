require "rails_helper"
require Rails.root.join("db/migrate/20261225100000_add_versions_to_places")

# AddVersionsToPlaces fills in the file every place of the website counts in.
# Its columns are there already; what is run here is only that part.
RSpec.describe "Place versions migration" do
  it "gives the website's places the file they were saved in, and leaves the Kindle's alone" do
    user = create(:user)
    book = create(:book)
    epub = create(:book_file, book: book, text_sha256: "b" * 64)
    create(:book_file, book: book, format: "pdf")
    plain = create(:reader_position, book: book, user: user)
    text = create(:reader_position, book: book, user: user, variant: "text")
    web = create(:annotation, book: book, cfi: "epubcfi(/6/2!/4)")
    kindle = create(:annotation, book: book, position_start: 5, position_end: 9)
    create(:reader_position, book: create(:book), user: user)

    migration = AddVersionsToPlaces.new
    allow(migration).to receive(:add_column)
    ActiveRecord::Migration.suppress_messages { migration.up }

    expect([ plain, text, web, kindle ].map { |row| row.reload.cfi_sha256 }).to eq([ epub.sha256, "b" * 64, epub.sha256, nil ])
    expect(kindle.kindle_sha256).to be_nil
  end
end
