# File-less catalog entries: books the owner has in a store's own reader (see
# Book#external_entry?). Added by hand or imported from CSV. Nothing here
# contacts a store.
class ExternalBooksController < ApplicationController
  FIELDS = %i[store external_url purchased_on drm_free_available drm_free_hint note].freeze

  def new
    @book = Book.new(external_entry: true)
  end

  def create
    @book = Book.new(book_params)
    @book.external_entry = true
    if @book.save
      IndexBookJob.perform_later(@book.id)
      EmbedBookJob.perform_later(@book.id) if Library::Embeddings.available?
      redirect_to @book, notice: "External book added."
    else
      render :new, status: :unprocessable_entity
    end
  end

  def new_import
  end

  def import
    text = params[:csv_file].respond_to?(:read) ? params[:csv_file].read(Library::ExternalCsvImport::MAX_BYTES + 1) : params[:csv_text]
    @result = Library::ExternalCsvImport.call(text.to_s)
    render :new_import, status: (@result.error ? :unprocessable_entity : :ok)
  end

  private

  def book_params
    params.expect(book: [ :title, :author, :series, :series_index, *FIELDS ])
  end
end
