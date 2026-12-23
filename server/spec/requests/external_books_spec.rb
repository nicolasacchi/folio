require "rails_helper"

RSpec.describe "External (file-less) catalog entries", type: :request do
  include ActiveJob::TestHelper

  let!(:user) { create(:user) }
  let!(:device) { create(:device) }

  before do
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  after { FileUtils.rm_rf(UploadsController::STASH_ROOT) }

  def external(attrs = {})
    create(:book, { title: "Owned Elsewhere", author: "Some Author", external_entry: true, store: "Kobo",
                    external_url: "https://reader.example.com/b/1" }.merge(attrs))
  end

  describe "the cached shelf counts" do
    it "are dropped as soon as an external entry is added or converted" do
      expect(Rails.cache).to receive(:delete).with("library_stats").at_least(:once)
      entry = external
      entry.update!(external_entry: false)
    end
  end

  describe "adding by hand" do
    it "creates a file-less entry" do
      expect {
        post external_books_path, params: { book: {
          title: "The Name of the Rose", author: "Umberto Eco", store: "Kobo",
          external_url: "https://example.com/rose", purchased_on: "2024-03-01",
          drm_free_available: "1", drm_free_hint: "Account > Downloads", note: "gift"
        } }
      }.to change(Book, :count).by(1)

      book = Book.order(:id).last
      expect(response).to redirect_to(book_path(book))
      expect(book).to be_external_entry
      expect(book.book_files).to be_empty
      expect(book).to have_attributes(store: "Kobo", purchased_on: Date.new(2024, 3, 1), drm_free_available: true,
                                      drm_free_hint: "Account > Downloads", note: "gift")
    end

    it "rejects a non-http(s) link" do
      expect {
        post external_books_path, params: { book: { title: "X", external_url: "javascript:alert(1)" } }
      }.not_to change(Book, :count)

      expect(response).to have_http_status(:unprocessable_entity)
      expect(response.body).to include("must be a web address")
    end

    it "rejects a second entry with the same title, author and store" do
      external
      expect {
        post external_books_path, params: { book: { title: " owned  elsewhere ", author: "some author", store: "KOBO" } }
      }.not_to change(Book, :count)

      expect(response.body).to include("already in the catalog")
    end
  end

  describe "the book page" do
    it "shows an Open in <store> link with a safe rel, a DRM-free hint, and no Read, Send or Files" do
      book = external(drm_free_available: true, drm_free_hint: "Use the Download menu")
      get book_path(book)

      html = Nokogiri::HTML(response.body)
      link = html.at_css("a[href='https://reader.example.com/b/1']")
      expect(link.text).to include("Open in Kobo")
      expect(link["rel"]).to eq("noopener noreferrer")
      expect(response.body).to include("Use the Download menu")
      expect(response.body).not_to include("Read in browser")
      expect(response.body).not_to include("Send to")
      expect(response.body).not_to include('id="book_files"')
    end

    it "is editable, including the store fields, and keeps validating the link" do
      book = external
      patch book_path(book), params: { book: { store: "Feltrinelli", external_url: "ftp://x" } }
      expect(response).to have_http_status(:unprocessable_entity)

      patch book_path(book), params: { book: { store: "Feltrinelli", external_url: "https://f.example/1" } }
      expect(book.reload.store).to eq("Feltrinelli")
    end

    it "does not let a normal book take store fields" do
      normal = create(:book)
      patch book_path(normal), params: { book: { title: "Renamed", store: "Kobo" } }
      expect(normal.reload).to have_attributes(title: "Renamed", store: nil)
    end
  end

  describe "the shelf" do
    let!(:entry) { external(drm_free_available: true) }
    let!(:plain_external) { external(title: "Plain external", store: "IBS") }
    let!(:normal) { create(:book, title: "Normal") }

    before { Rails.cache.clear }

    it "marks external entries and filters on them" do
      get root_path
      expect(response.body).to include("shelf-item--external")

      get root_path(external: 1)
      expect(response.body).to include("Owned Elsewhere").and include("Plain external")
      expect(response.body).not_to include("Normal</span>")
    end

    it "lists only the ones with a DRM-free download under drmfree" do
      get root_path(drmfree: 1)
      expect(response.body).to include("Owned Elsewhere")
      expect(response.body).not_to include("Plain external")
    end

    it "shows the counts" do
      get root_path
      expect(response.body).to include("2 external").and include("1 DRM-free to fetch")
    end
  end

  describe "everything that needs a file" do
    let!(:entry) { external }

    it "keeps the reader out" do
      get read_book_path(entry)
      expect(response).to redirect_to(book_path(entry))
      expect(entry.conversions).to be_empty
    end

    it "does not queue it for a Kindle" do
      expect { post deliveries_path, params: { book_id: entry.id, device_id: device.id } }
        .not_to change(Delivery, :count)
      expect(flash[:alert]).to include("external book")
    end

    it "refuses full-text indexing and conversions" do
      expect { post reindex_book_path(entry) }.not_to have_enqueued_job(IndexBookJob)
      expect(entry.reload.fulltext_enabled).to be(false)

      expect { post book_conversions_path(entry, target_format: "epub") }.not_to change(Conversion, :count)
    end

    it "offers no usable, readable or Kindle file" do
      expect(entry.kindle_file).to be_nil
      expect(entry.readable_file).to be_nil
      expect(entry.conversion_blocker("epub")).to include("external book")
    end

    it "is not downloadable" do
      get download_book_path(entry)
      expect(response).to redirect_to(book_path(entry))
    end

    it "is skipped by the convert-all and enrich-all operations" do
      expect { CatalogOperationJob.perform_now("convert_all") }.not_to have_enqueued_job(EnsureKindleFormatJob)
      expect { CatalogOperationJob.perform_now("enrich_all") }.not_to have_enqueued_job(EnrichBookJob)
      expect(EnrichBookJob.perform_now(entry.id)).to be_nil
    end

    it "is not on the OPDS catalog or in its search" do
      BookSearch.index_book!(entry)
      auth = { "HTTP_AUTHORIZATION" => ActionController::HttpAuthentication::Basic.encode_credentials(user.email_address, "password") }

      get "/opds/books", headers: auth
      expect(response.body).not_to include(entry.title)
      get "/opds/search", params: { q: entry.title }, headers: auth
      expect(response).to have_http_status(:ok)
      expect(response.body).not_to include("<title>#{entry.title}</title>")
    end
  end

  describe "duplicates and merging" do
    it "never groups an external entry with a same-titled real book" do
      external(title: "Same", author: "A")
      create(:book, title: "Same", author: "A")

      expect(Library::DuplicateGroups.tuples).to be_empty
    end

    it "does not delete an external entry used as a merge source, nor via the page" do
      entry = external(title: "Same", author: "A")
      target = create(:book, title: "Same", author: "A")
      create(:book_file, book: target)

      expect(Library::MergeBooks.call(entry, target)).to eq([])
      post merge_duplicates_path, params: { target_id: target.id, source_ids: [ entry.id ] }
      expect(Book.exists?(entry.id)).to be(true)
    end

    it "turns an external merge target into a normal book when a file moves in" do
      entry = external(title: "Same", author: "A")
      source = create(:book, title: "Same", author: "A")
      create(:book_file, :on_disk, book: source, format: "epub")

      Library::MergeBooks.call(source, entry)

      expect(entry.reload.external_entry).to be(false)
      expect(entry.book_files.count).to eq(1)
    end
  end

  describe "storage garbage collection" do
    it "keeps an external entry's cover reference and does not trip on it" do
      entry = external
      expect(Library::StorageGc.referenced_paths).to include(Library.covers_root.join("#{entry.public_id}.jpg").to_s)
      expect { Library::StorageGc.sweep!(grace: 0.seconds) }.not_to raise_error
    end
  end

  describe "scans" do
    it "pruning a missing file never removes an external entry" do
      entry = external
      Library::Scan.prune_missing!
      expect(Book.exists?(entry.id)).to be(true)
    end
  end

  describe "uploading a real file" do
    let!(:entry) { external(title: "Salt", author: "Ada Author") }

    it "enqueues an ingest into that book" do
      upload = fixture_file_upload("The Salt Road -- Ada Author.txt", "text/plain")

      expect { post uploads_path, params: { files: [ upload ], book_id: entry.id } }
        .to have_enqueued_job(IngestUploadJob).with(anything, original_filename: "The Salt Road -- Ada Author.txt", book_id: entry.id)
      expect(response).to redirect_to(book_path(entry))
    end

    it "ignores book_id for a book that is not an external entry" do
      normal = create(:book)
      upload = fixture_file_upload("The Salt Road -- Ada Author.txt", "text/plain")

      expect { post uploads_path, params: { files: [ upload ], book_id: normal.id } }
        .to have_enqueued_job(IngestUploadJob).with(anything, original_filename: anything, book_id: nil)
    end

    it "turns the entry into a normal book and keeps its store facts (DRM detection runs as for any file)" do
      Dir.mktmpdir do |dir|
        path = File.join(dir, "salt.txt")
        File.write(path, "plain text of the book " * 20)

        expect(Library::Drm).to receive(:detect).and_call_original
        result = Library::Ingest.call(path, original_filename: "salt.txt", book: entry, enqueue_followups: false)

        expect(result.book).to eq(entry)
        entry.reload
        expect(entry.external_entry).to be(false)
        expect(entry).not_to be_external_entry
        expect(entry.store).to eq("Kobo")
        expect(entry.book_files.count).to eq(1)
        expect(entry.kindle_file).to be_present
      end
    end
  end
end
