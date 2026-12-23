# Browsable highlights & notes of every reader, from the Kindles and the web
# reader, and the same as a file (Annotations::Export).
class AnnotationsController < ApplicationController
  PER_PAGE = 50
  # What a file name may keep of a title: with a date and a reader's name it
  # stays under the 255 bytes a file system allows, in any script.
  FILENAME_PART = 50

  before_action :set_filters

  def index
    scope = filtered.includes(:book, :device, :user).recent

    @total = scope.count
    @page = [ params[:page].to_i, 1 ].max
    @annotations = scope.offset((@page - 1) * PER_PAGE).limit(PER_PAGE)
    # The chips count the reader's when one is chosen, everybody's otherwise.
    @counts = (@reader ? Annotation.where(user_id: @reader.id) : Annotation).group(:kind).count
  end

  # Everything the index lists with the same parameters, all pages of it, or
  # with ?book_id= what one book's page does. Markdown unless .csv is asked for.
  def export
    book = Book.find(params[:book_id].to_s) if params[:book_id].present?
    scope = book ? filtered.where(book_id: book.id) : filtered
    format = params[:format] == "csv" ? "csv" : "md"

    response.content_type = "#{format == "csv" ? "text/csv" : "text/markdown"}; charset=utf-8"
    response.headers["Content-Disposition"] =
      ActionDispatch::Http::ContentDisposition.format(disposition: "attachment", filename: export_name(book, format))
    self.response_body = Annotations::Export.new(scope, format)
  end

  private

  def set_filters
    @kind = Annotation::KINDS.include?(params[:kind]) ? params[:kind] : nil
    @query = params[:q].to_s.strip
    # ?reader=<user id>: the highlights and notes that reader made. Only
    # with somebody to tell apart, like the names beside the rows.
    @reader = readers.find { |reader| reader.id.to_s == params[:reader].to_s } if reader_profiles?
  end

  def filtered
    scope = Annotation.with_content
    scope = scope.where(kind: @kind) if @kind
    scope = scope.where(user_id: @reader.id) if @reader
    scope = scope.where("annotations.content LIKE ?", "%#{Annotation.sanitize_sql_like(@query)}%") if @query.present?
    scope
  end

  # "notes-the-salt-meridian-serena-2026-12-10.md". Letters of every script
  # stay: a title in Cyrillic or Japanese still names its file.
  def export_name(book, format)
    parts = [ book&.title, @reader&.name ].map do |part|
      part.to_s.downcase.gsub(/[^\p{L}\p{M}\p{N}]+/, "-").first(FILENAME_PART).gsub(/\A-|-\z/, "")
    end
    "#{[ "notes", *parts, Date.current.iso8601 ].compact_blank.join("-")}.#{format}"
  end
end
