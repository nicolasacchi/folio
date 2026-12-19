require "rails_helper"

RSpec.describe "DRM counts, badge and shelf filter", type: :request do
  let!(:user) { create(:user, password: "password") }

  def sign_in
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  describe "scan page counts" do
    it "does not count protected-only books as to convert, nor their old failures as failed" do
      locked = create(:book)
      locked_file = create(:book_file, book: locked, format: "epub", drm: "adept")
      create(:conversion, book: locked, book_file: locked_file, target_format: "mobi", status: "failed", error: "Calibre said no")
      create(:conversion, book: locked, book_file: locked_file, target_format: "azw3", status: "failed", error: Conversion::DRM_REFUSAL)
      open_book = create(:book)
      open_file = create(:book_file, book: open_book, format: "epub", drm: "none")
      create(:conversion, book: open_book, book_file: open_file, target_format: "mobi", status: "failed", error: "real failure")
      mixed = create(:book)
      create(:book_file, book: mixed, format: "azw3", drm: "mobi")
      create(:book_file, book: mixed, format: "epub", drm: "none")

      expect(LibraryScansController.to_convert_count).to eq(2) # open_book and mixed
      expect(LibraryScansController.failed_conversions_count).to eq(1)
    end
  end

  describe "shelf" do
    before { sign_in }

    it "keeps the DRM filter when the sort order is changed" do
      create(:book_file, book: create(:book), format: "epub", drm: "adept")

      get root_path(drm: 1)

      expect(response.body).to match(/<input[^>]*name="drm"[^>]*value="1"|<input[^>]*value="1"[^>]*name="drm"/)
    end

    it "shows no conversion-failed badge for a book whose only failure is on a protected file" do
      locked = create(:book, title: "Locked Badge Book")
      file = create(:book_file, book: locked, format: "epub", drm: "adept")
      create(:conversion, book: locked, book_file: file, target_format: "mobi", status: "failed", error: "Calibre said no")

      get root_path

      expect(response.body).to include("Locked Badge Book")
      expect(response.body).not_to include("Conversion failed")
    end

    it "still shows the badge for a genuine failure" do
      open_book = create(:book, title: "Open Badge Book")
      file = create(:book_file, book: open_book, format: "epub", drm: "none")
      create(:conversion, book: open_book, book_file: file, target_format: "mobi", status: "failed", error: "real failure")

      get root_path

      expect(response.body).to include("Conversion failed")
    end
  end
end
