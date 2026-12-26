# Highlights/notes/bookmarks for the in-browser reader (session auth).
#
# Every row lives in the shared `annotations` table alongside the ones
# `Library::Clippings` imports from a physical Kindle's "My Clippings.txt"
# (source "clippings"). This controller only ever creates/mutates rows with
# source "web", attributed to the single synthetic Device.web_reader! — see
# that method for why — and to the signed-in user, who made them.
# Clippings-sourced rows are read-only here except for
# `locate`, which lets the frontend cache a client-resolved CFI onto them
# (clippings only carry Kindle locations/pages, not CFIs) without touching
# anything else about the row.
#
# A CFI is a place in one version of the book (Annotation#cfi_sha256), and the
# client says in `cfi_sha256` which one it shows. A row whose CFI is of another
# version is listed without it, as `stale_cfi`; the client finds the passage
# again by its words and sends the new place to `locate`.
class ReaderAnnotationsController < ApplicationController
  before_action :set_book
  before_action :set_annotation, only: %i[update destroy locate]

  def index
    annotations = @book.annotations.readable.includes(:device, :user)
      .order(Arel.sql("location_start IS NULL, location_start ASC, added_at ASC"))

    render json: annotations.map { |annotation| annotation_json(annotation, shown: params[:cfi_sha256].presence) }
  end

  def create
    cfi = create_params[:cfi].presence
    if cfi.blank?
      return render json: { errors: [ "cfi can't be blank" ] }, status: :unprocessable_content
    end

    device = Device.web_reader!
    fingerprint = web_fingerprint(kind: create_params[:kind], cfi: cfi)

    existing = Annotation.find_by(book: @book, device: device, kind: create_params[:kind], cfi: cfi, cfi_sha256: [ nil, cfi_sha256 ])
    return render json: annotation_json(existing), status: :ok if existing

    annotation = Annotation.new(
      book: @book,
      device: device,
      user: Current.user,
      source: "web",
      kind: create_params[:kind],
      cfi: cfi,
      cfi_sha256: cfi_sha256,
      content: create_params[:content],
      note: create_params[:note],
      color: create_params[:color],
      added_at: Time.current,
      fingerprint: fingerprint,
      raw_title: @book.title,
      raw_author: @book.author
    )

    if annotation.save
      Deliveries::Expiry.reconsider(@book.deliveries)
      render json: annotation_json(annotation), status: :created
    else
      render json: { errors: annotation.errors.full_messages }, status: :unprocessable_content
    end
  rescue ActiveRecord::RecordNotUnique
    # Concurrent create of the same cfi+kind — someone else just won the
    # race to insert it; hand back the row that landed.
    render json: annotation_json(Annotation.find_by(device: device, fingerprint: fingerprint)), status: :ok
  end

  def update
    return head :forbidden unless @annotation.source == "web"

    if @annotation.update(update_params)
      render json: annotation_json(@annotation), status: :ok
    else
      render json: { errors: @annotation.errors.full_messages }, status: :unprocessable_content
    end
  end

  def destroy
    return head :forbidden unless @annotation.source == "web"

    @annotation.destroy!
    head :no_content
  end

  # Any source — this is how a Kindle clipping (no CFI of its own) picks up
  # a CFI the frontend resolved by locating the clipping's snippet in the
  # book text, and any row a new one after the book was replaced. Never
  # overwrites a CFI that is good in the present file unless force=true, and a
  # page that still shows an older file changes nothing.
  def locate
    cfi = locate_params[:cfi].presence
    force = ActiveModel::Type::Boolean.new.cast(params[:force])

    move_to(cfi) if cfi && present_file? && (@annotation.cfi.blank? || stale?(@annotation, cfi_sha256) || force)

    render json: annotation_json(@annotation, shown: params[:cfi_sha256].presence), status: :ok
  end

  private

  def set_book
    @book = Book.find(params[:id])
  end

  def set_annotation
    @annotation = @book.annotations.find(params[:annotation_id])
  end

  def create_params
    params.permit(:kind, :cfi, :content, :note, :color)
  end

  def update_params
    params.permit(:color, :note)
  end

  def locate_params
    params.permit(:cfi)
  end

  # The file the client's CFIs are places in; a client that does not say shows
  # the present one.
  def cfi_sha256
    @cfi_sha256 ||= params[:cfi_sha256].presence || @book.readable_file&.sha256
  end

  def present_file?
    file = @book.readable_file
    file.nil? || [ file.sha256, file.text_sha256 ].include?(cfi_sha256)
  end

  def stale?(annotation, shown)
    annotation.cfi.present? && annotation.cfi_sha256.present? && annotation.cfi_sha256 != shown
  end

  # Where another row of the same kind is at that very place already, this one
  # stays as it is.
  def move_to(cfi)
    changes = { cfi: cfi, cfi_sha256: cfi_sha256 }
    changes[:fingerprint] = web_fingerprint(kind: @annotation.kind, cfi: cfi) if @annotation.source == "web"
    @annotation.reload unless @annotation.update(changes)
  rescue ActiveRecord::RecordNotUnique
    @annotation.reload
  end

  def web_fingerprint(kind:, cfi:)
    Digest::SHA256.hexdigest([ "web", @book.id, kind, cfi, cfi_sha256 ].compact.join(":"))
  end

  # shown: the file the client shows, when it says so.
  def annotation_json(annotation, shown: nil)
    stale = shown.present? && stale?(annotation, shown)
    {
      id: annotation.id,
      kind: annotation.kind,
      source: annotation.source,
      content: annotation.content,
      note: annotation.note,
      color: annotation.color,
      cfi: (annotation.cfi unless stale),
      stale_cfi: (annotation.cfi if stale),
      location_start: annotation.location_start,
      location_end: annotation.location_end,
      page: annotation.page,
      device_name: annotation.device.name,
      # Who made it; nil for nobody's, and where there is one reader only.
      reader_name: (annotation.user&.name if reader_profiles?),
      added_at: annotation.added_at
    }
  end
end
