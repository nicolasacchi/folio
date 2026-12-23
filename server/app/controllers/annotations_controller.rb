# Browsable highlights & notes of every reader, from the Kindles and the web
# reader.
class AnnotationsController < ApplicationController
  PER_PAGE = 50

  def index
    @kind = Annotation::KINDS.include?(params[:kind]) ? params[:kind] : nil
    @query = params[:q].to_s.strip
    # ?reader=<user id>: the highlights and notes that reader made. Only
    # with somebody to tell apart, like the names beside the rows.
    @reader = readers.find { |reader| reader.id.to_s == params[:reader].to_s } if reader_profiles?

    scope = Annotation.with_content.includes(:book, :device, :user).recent
    scope = scope.where(kind: @kind) if @kind
    scope = scope.where(user_id: @reader.id) if @reader
    scope = scope.where("content LIKE ?", "%#{Annotation.sanitize_sql_like(@query)}%") if @query.present?

    @total = scope.count
    @page = [ params[:page].to_i, 1 ].max
    @annotations = scope.offset((@page - 1) * PER_PAGE).limit(PER_PAGE)
    # The chips count the reader's when one is chosen, everybody's otherwise.
    @counts = (@reader ? Annotation.where(user_id: @reader.id) : Annotation).group(:kind).count
  end
end
