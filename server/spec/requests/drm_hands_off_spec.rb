require "rails_helper"

# System-level: a DRM-protected file is labelled and kept, but never
# converted, read, indexed or delivered. A plain download stays allowed.
RSpec.describe "DRM hands-off", type: :request do
  let!(:user) { create(:user, password: "password") }
  let!(:device) { create(:device) }
  let(:api_headers) { { "X-Api-Token" => device.raw_token } }
  let(:opds_auth) { { "HTTP_AUTHORIZATION" => ActionController::HttpAuthentication::Basic.encode_credentials(user.email_address, "password") } }

  let!(:book) { create(:book, title: "Locked Away") }
  let!(:protected_file) { create(:book_file, :on_disk, book: book, format: "epub", drm: "adept") }

  def sign_in
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  before do
    allow(Calibre).to receive(:convert).and_raise("Calibre must not run")
    allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false)
  end

  describe "book page" do
    before { sign_in }

    it "labels the file, explains what Folio will not do, and offers a plain download" do
      get book_path(book)

      expect(response.body).to include("DRM-protected (Adobe)")
      expect(response.body).to include("never").and include("DRM-free or watermarked copies")
      expect(response.body).to include(download_book_path(book, fmt: "epub"))
      expect(response.body).not_to include("Read in browser")
      expect(response.body).not_to include("Convert to")
    end

    it "offers no Send to Kindle button" do
      get book_path(book)

      expect(response.body).not_to include("Send to #{device.name}")
      expect(response.body).to include("Not sent to a Kindle")
    end

    it "downloads the original file byte for byte" do
      get download_book_path(book, fmt: "epub")

      expect(response).to have_http_status(:ok)
      expect(response.body).to eq(File.binread(protected_file.absolute_path))
    end

    it "marks an inconclusive check as unknown without calling it protected" do
      protected_file.update_columns(drm: "unknown")
      get book_path(book)

      expect(response.body).to include("protection could not be checked")
      expect(response.body).not_to include("never tries to remove")
    end
  end

  describe "reader" do
    before { sign_in }

    it "shows a plain explanation and queues nothing" do
      expect { get read_book_path(book) }.not_to change(Conversion, :count)

      expect(response).to have_http_status(:ok)
      expect(response.body).to include("DRM-protected (Adobe)")
      expect(response.body).to include("can&#39;t be opened in the browser reader").or include("can't be opened in the browser reader")
      expect(response.body).not_to include("Preparing a readable copy")
      expect(response.body).not_to include("data-controller=\"reader\"")
    end

    it "never serves the protected file to the reader" do
      get read_book_file_path(book)

      expect(response).to have_http_status(:not_found)
    end

    it "reads the unprotected file of a mixed book" do
      pdf = create(:book_file, :on_disk, book: book, format: "pdf", drm: "none")
      get read_book_file_path(book)

      expect(response).to have_http_status(:ok)
      expect(response.body).to eq(File.binread(pdf.absolute_path))
    end
  end

  describe "conversions" do
    before { sign_in }

    it "refuses to create a conversion from a protected file" do
      expect {
        post book_conversions_path(book, target_format: "azw3")
      }.not_to change(Conversion, :count)

      expect(response).to redirect_to(book_path(book))
      expect(flash[:alert]).to include("DRM-protected")
    end

    it "refuses OCR of a protected pdf" do
      protected_file.update_columns(format: "pdf", drm: "pdf")

      expect {
        post book_conversions_path(book, kind: "ocr")
      }.not_to change(Conversion, :count)
    end

    it "converts a mixed book from its unprotected file" do
      docx = create(:book_file, book: book, format: "docx", drm: "none")

      expect { post book_conversions_path(book, target_format: "azw3") }.to change(Conversion, :count).by(1)
      expect(Conversion.last.book_file).to eq(docx)
    end
  end

  describe "sending to a Kindle" do
    before { sign_in }

    it "refuses to queue a protected book, with a clear message" do
      expect {
        post deliveries_path, params: { book_id: book.id, device_id: device.id }
      }.not_to change(Delivery, :count)

      expect(flash[:alert]).to include("DRM-protected")
    end

    it "queues a mixed book and delivers only the unprotected file" do
      azw3 = create(:book_file, :on_disk, book: book, format: "azw3", drm: "none")

      expect {
        post deliveries_path, params: { book_id: book.id, device_id: device.id }
      }.to change(Delivery, :count).by(1)

      get "/api/v1/manifest", headers: api_headers
      expect(response.parsed_body["items"].map { |item| item["format"] }).to eq([ "azw3" ])
      expect(response.parsed_body["items"].first["sha256"]).to eq(azw3.sha256)
    end

    it "keeps a protected-only book out of the device manifest even if a delivery row exists" do
      create(:delivery, book: book, device: device)

      get "/api/v1/manifest", headers: api_headers

      expect(response.parsed_body["items"]).to be_empty
    end

    it "does not hand a protected file to a device even when asked by format" do
      create(:delivery, book: book, device: device)

      get "/api/v1/books/#{book.public_id}/file", params: { fmt: "epub" }, headers: api_headers

      expect(response).to have_http_status(:not_found)
    end

    it "never prepares a protected delivery copy" do
      allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_call_original
      mobi = create(:book_file, :on_disk, book: create(:book), format: "azw3", drm: "mobi")
      create(:delivery, book: mobi.book, device: device)

      expect {
        get "/api/v1/manifest", headers: api_headers
      }.not_to have_enqueued_job(PrepareKindleFileJob)
    end
  end

  describe "OPDS" do
    it "still downloads the original file" do
      get "/opds/entries/#{book.public_id}/file", params: { fmt: "epub" }, headers: opds_auth

      expect(response).to have_http_status(:ok)
      expect(response.body).to eq(File.binread(protected_file.absolute_path))
    end
  end

  describe "library scan page" do
    before do
      sign_in
      # The queue DB is not loaded in test (see library_scan_progress_spec):
      # pre-seed the cached counts, taking the DRM numbers from the real query.
      @previous_cache = Rails.cache
      Rails.cache = ActiveSupport::Cache::MemoryStore.new
      Rails.cache.write("catalog_counts", {
        books: 1, to_convert: 0, fulltext_pending: 0, duplicate_groups: 0, to_enrich: 0, embedded: nil,
        queued: 0, failed_conversions: 0, drm_protected: BookFile.drm_protected.count, drm_unchecked: 0
      })
    end

    after { Rails.cache = @previous_cache }

    before { allow(Library::Scan).to receive(:roots).and_return([ Pathname.new("/books") ]) }

    it "counts protected files and links to the filter" do
      get library_scan_path

      expect(response.body).to include("1 DRM-protected files")
      expect(response.body).to include(root_path(drm: 1))
    end

    it "filters the shelf to books with a protected file" do
      other = create(:book, title: "Plain Shelf Book")
      create(:book_file, book: other, format: "epub", drm: "none")

      get root_path(drm: 1)

      expect(response.body).to include("Locked Away")
      expect(response.body).not_to include("Plain Shelf Book")
    end
  end

  describe "uploading a protected file" do
    before do
      allow(Calibre).to receive(:metadata).and_return({})
      allow(Calibre).to receive(:extract_cover).and_return(false)
    end

    it "imports it without a failure and without a conversion" do
      stashed = Rails.root.join("tmp", "drm-upload-spec.epub")
      File.binwrite(stashed, DrmFixture.epub(encryption: DrmFixture.encryption_xml([ "urn:x" ])))

      expect(Rails.logger).not_to receive(:error)
      IngestUploadJob.perform_now(stashed.to_s, original_filename: "Locked Upload -- Someone.epub")

      expect(BookFile.find_by(drm: "epub_other")).to be_present
      expect(Conversion.count).to eq(0)
      expect(EnsureKindleFormatJob).not_to have_been_enqueued
    end
  end

  describe "upload page" do
    before { sign_in }

    it "tells the truth about the Kindle format and mentions DRM" do
      get new_upload_path

      expect(response.body).to include("joint MOBI")
      expect(response.body).not_to include("converted to AZW3")
      expect(response.body).to include("DRM-protected files are kept and labelled")
    end
  end

  describe "KFX-only book" do
    let!(:kfx_book) { create(:book, title: "Kfx Only") }
    let!(:kfx) { create(:book_file, :on_disk, book: kfx_book, format: "kfx", drm: "none") }

    before { sign_in }

    it "gets a clear cannot-be-converted state in the reader instead of a conversion" do
      expect { get read_book_path(kfx_book) }.not_to change(Conversion, :count)

      expect(response.body).to include("KFX files cannot be converted")
    end

    it "refuses an explicit conversion with the same message" do
      expect { post book_conversions_path(kfx_book, target_format: "epub") }.not_to change(Conversion, :count)

      expect(flash[:alert]).to include("KFX files cannot be converted")
    end
  end

  describe "conversion retry cap" do
    before { sign_in }

    let!(:source) { create(:book_file, :epub_fixture, book: create(:book), format: "epub") }
    let(:plain) { source.book }

    it "does not re-enqueue an identical failed epub conversion on a reader page load" do
      source.update_columns(format: "docx", drm: "none")
      create(:conversion, book: plain, book_file: source, target_format: "epub", status: "failed", error: "boom")

      expect { 3.times { get read_book_path(plain) } }.not_to change(Conversion, :count)
      expect(response.body).to include("Try again")
    end

    it "retries on an explicit user action" do
      source.update_columns(format: "docx", drm: "none")
      create(:conversion, book: plain, book_file: source, target_format: "epub", status: "failed", error: "boom")

      expect { post book_conversions_path(plain, target_format: "epub") }.to change(Conversion, :count).by(1)
    end
  end
end
