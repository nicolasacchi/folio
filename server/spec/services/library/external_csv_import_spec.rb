require "rails_helper"

RSpec.describe Library::ExternalCsvImport do
  include ActiveJob::TestHelper

  let(:csv) do
    <<~CSV
      title,author,store,url,purchased_on,drm_free
      The Name of the Rose,Umberto Eco,Kobo,https://example.com/rose,2024-03-01,no
      Kindle Only,Some Author,Amazon Kindle,https://example.com/k,15/04/2023,yes
      ,Nobody,Kobo,,,
      Bad Link,A,Kobo,javascript:alert(1),,
      Bad Date,A,Kobo,,yesterday,
      Bad Flag,A,Kobo,,,maybe
    CSV
  end

  it "imports valid rows and reports each rejected one with its row number" do
    result = described_class.call(csv)

    expect(result).to have_attributes(created: 2, skipped: 0, error: nil)
    expect(result.rejected.map { |r| r[:row] }).to eq([ 4, 5, 6, 7 ])
    expect(result.rejected.map { |r| r[:reason] }).to match([
      /title is missing/, /web address/, /purchased_on/, /drm_free/
    ])
    kindle = Book.find_by!(title: "Kindle Only")
    expect(kindle).to have_attributes(external_entry: true, store: "Amazon Kindle", drm_free_available: true,
                                      purchased_on: Date.new(2023, 4, 15))
    expect(kindle.book_files).to be_empty
  end

  it "is idempotent on title+author+store" do
    described_class.call(csv)

    expect { @again = described_class.call(csv) }.not_to change(Book, :count)
    expect(@again).to have_attributes(created: 0, skipped: 2)
  end

  it "matches case, spacing and a differing store as the key says" do
    described_class.call("title,author,store\nDune,Frank Herbert,Kobo\n")

    same = described_class.call("title,author,store\n dune ,FRANK  HERBERT,kobo\n")
    other_store = described_class.call("title,author,store\nDune,Frank Herbert,IBS\n")

    expect(same.skipped).to eq(1)
    expect(other_store.created).to eq(1)
  end

  it "dedupes inside a single file" do
    result = described_class.call("title,author,store\nA,B,C\nA,B,C\n")

    expect(result).to have_attributes(created: 1, skipped: 1)
  end

  it "tolerates missing columns, semicolons, a BOM and header aliases" do
    result = described_class.call("﻿Titolo;Autore\nIl nome della rosa;Umberto Eco\n")

    expect(result.created).to eq(1)
    expect(Book.last).to have_attributes(title: "Il nome della rosa", author: "Umberto Eco", store: nil)
  end

  it "needs a title column" do
    result = described_class.call("author,store\nX,Y\n")

    expect(result.error).to include("No title column")
    expect(Book.count).to eq(0)
  end

  it "reports an empty paste and malformed CSV without raising" do
    expect(described_class.call("   ").error).to be_present
    expect(described_class.call("title\n\"unterminated").error).to include("could not be read")
  end

  it "enqueues metadata indexing for each new book" do
    expect { described_class.call("title\nOne\nTwo\n") }.to have_enqueued_job(IndexBookJob).twice
  end

  it "caps the number of rows" do
    stub_const("#{described_class}::MAX_ROWS", 2)

    expect(described_class.call("title\nA\nB\nC\n").error).to include("Too many rows")
  end
end

RSpec.describe "CSV import page", type: :request do
  let!(:user) { create(:user) }

  before { post session_path, params: { email_address: user.email_address, password: "password" } }

  it "accepts pasted text and shows the report" do
    post import_external_books_path, params: { csv_text: "title,url\nGood,https://e.com/1\nBad,nope\n" }

    expect(response).to have_http_status(:ok)
    expect(response.body).to include("1 book added").and include("Row 3").and include("web address")
  end

  it "accepts an uploaded file" do
    file = Rack::Test::UploadedFile.new(StringIO.new("title\nFrom file\n"), "text/csv", original_filename: "b.csv")
    post import_external_books_path, params: { csv_file: file }

    expect(Book.find_by(title: "From file")).to be_external_entry
  end

  it "renders the form" do
    get new_import_external_books_path
    expect(response.body).to include("drm_free")
  end

  describe "encodings" do
    it "transcodes Windows-1252 files instead of dropping accented letters" do
      bytes = "title;author\nPerch\xE9 no;Niccol\xF2 Ammaniti\n".b
      result = Library::ExternalCsvImport.call(bytes)

      expect(result).to have_attributes(created: 1, error: nil, rejected: [])
      expect(Book.find_by!(title: "Perché no").author).to eq("Niccolò Ammaniti")
    end

    it "reads UTF-16 files with a byte-order mark" do
      bytes = "\xFF\xFE".b + "title,author\nPerché no,Niccolò Ammaniti\n".encode("UTF-16LE").b

      expect(Library::ExternalCsvImport.call(bytes)).to have_attributes(created: 1, error: nil)
      expect(Book.find_by!(title: "Perché no").author).to eq("Niccolò Ammaniti")
    end
  end

  it "refuses an oversize file" do
    stub_const("Library::ExternalCsvImport::MAX_BYTES", 50)
    result = Library::ExternalCsvImport.call("title\n" + ("A long title\n" * 10))

    expect(result.error).to match(/too large/)
    expect(Book.count).to eq(0)
  end

  it "does not recreate an entry that has since become a normal book" do
    Library::ExternalCsvImport.call("title,author,store\nDune,Frank Herbert,Kobo\n")
    Book.find_by!(title: "Dune").update!(external_entry: false)

    result = nil
    expect { result = Library::ExternalCsvImport.call("title,author,store\nDune,Frank Herbert,Kobo\n") }.not_to change(Book, :count)
    expect(result).to have_attributes(created: 0, skipped: 1)
  end
end
