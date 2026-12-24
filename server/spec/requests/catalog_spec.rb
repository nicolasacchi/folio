require 'rails_helper'

RSpec.describe "Catalog", type: :request do
  let!(:user) { create(:user) }

  before do
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  describe "POST /catalog/cancel_queued" do
    it "destroys pending conversions and fails conversions stuck in running" do
      book = create(:book)
      source = create(:book_file, book: book, format: "epub")
      pending = create(:conversion, book: book, book_file: source, target_format: "azw3", status: "pending")
      stuck = create(:conversion, book: book, book_file: source, target_format: "mobi", status: "running",
        started_at: 1.minute.ago)

      post catalog_cancel_queued_path

      expect(Conversion.exists?(pending.id)).to be(false)
      expect(stuck.reload).to be_failed
      expect(stuck.error).to eq("conversion timed out (worker stopped)")
      expect(response).to redirect_to(library_scan_path)
    end

    it "leaves conversions that are not pending/running untouched" do
      book = create(:book)
      source = create(:book_file, book: book, format: "epub")
      completed = create(:conversion, book: book, book_file: source, target_format: "azw3", status: "completed")

      post catalog_cancel_queued_path

      expect(completed.reload).to be_completed
    end
  end
end
