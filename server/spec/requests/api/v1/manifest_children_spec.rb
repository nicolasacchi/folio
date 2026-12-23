require "rails_helper"

# Children in the device manifest: `readers[].child`, `items[].home.children`
# and `leave_code`, which is all kindled has to go by while it is offline.
RSpec.describe "API v1 manifest (children)", type: :request do
  let!(:device) { create(:device, catalog_enabled: true, catalog_notes: true) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }
  let!(:nicola) { create(:user, email_address: "nik@example.com", name: "Nicola") }
  let!(:egon) { create(:user, email_address: "egon@example.com", name: "Egon", child: true) }

  before do
    allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false)
    allow(Library::HomeCovers).to receive(:ensure).and_return(nil)
  end

  def manifest
    get "/api/v1/manifest", headers: headers
    response.parsed_body
  end

  def delivered_book(owner: nil, **attributes)
    book = create(:book, **attributes)
    create(:book_file, :on_disk, book: book, format: "azw3")
    create(:delivery, book: book, device: device, owner: owner, delivered_at: 1.day.ago)
    book
  end

  def children_of(book)
    manifest["items"].find { |item| item["id"] == book.public_id }["home"]["children"]
  end

  it "says of every reader whether they are a child" do
    expect(manifest["readers"].to_h { |reader| [ reader["name"], reader["child"] ] })
      .to eq("Nicola" => false, "Egon" => true)
  end

  it "names the children a book suits, and nobody for a book that suits none" do
    elmer = create(:user, email_address: "elmer@example.com", name: "Elmer", child: true, child_categories: [])
    shelf = delivered_book(category: "fiction/kids_ya")
    own = delivered_book(owner: elmer)
    grown_up = delivered_book(owner: nicola, category: "fiction/crime")

    expect(children_of(shelf)).to eq([ egon.id.to_s ])
    expect(children_of(own)).to eq([ elmer.id.to_s ])
    expect(children_of(grown_up)).to eq([])

    ChildBook.create!(user: egon, book: shelf, allowed: false)
    ChildBook.create!(user: egon, book: grown_up, allowed: true)
    expect(children_of(shelf)).to eq([])
    expect(children_of(grown_up)).to eq([ egon.id.to_s ])
  end

  it "leaves the children and the code out with Reader profiles off" do
    device.update!(reader_profiles: false, leave_code: "4711")
    delivered_book(category: "fiction/kids_ya")

    body = manifest

    expect(body["items"].first["home"]).not_to have_key("children")
    expect(body["leave_code"]).to be_nil
    expect(body["readers"]).to eq([])
  end

  # The same vector is in kindled's own tests: the digits typed on the Kindle
  # are compared with this digest.
  it "carries the code only as the digest kindled compares with, and null while there is none" do
    expect(manifest).to include("leave_code" => nil)

    device.update!(leave_code: "4711")

    expect(manifest["leave_code"]).to eq("4fe64abaef31cef05bb2afb5c16aa3c17ea480c96ebddfdbf2f850dcce43e09f")
  end

  describe "the highlight of the day" do
    let!(:book) { delivered_book(title: "Harbour Lights", category: "fiction/kids_ya") }

    before do
      allow(Rails).to receive(:cache).and_return(ActiveSupport::Cache::MemoryStore.new)
      create(:annotation, book: book, device: device, user: egon, content: "The sea was a held breath.")
      expect(quote).to eq("text" => "The sea was a held breath.", "title" => "Harbour Lights")
    end

    def quote = manifest["readers"].find { |reader| reader["name"] == "Egon" }["quote"]

    it "quotes a child no highlight of a hidden book, from the moment it is hidden" do
      ChildBook.create!(user: egon, book: book, allowed: false)

      expect(quote).to be_nil
    end

    it "quotes a child no highlight of a book whose category is no longer one of theirs" do
      book.update!(category: "fiction/thriller")

      expect(quote).to be_nil
    end

    it "stays the same all day while the child marks more in the book" do
      20.times { |n| create(:annotation, book: book, device: device, user: egon, content: "Later passage #{n}.") }

      expect(quote["text"]).to eq("The sea was a held breath.")
    end
  end
end
