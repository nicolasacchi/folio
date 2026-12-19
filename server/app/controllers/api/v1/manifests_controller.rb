class Api::V1::ManifestsController < Api::V1::BaseController
  # The device manifest lists one deliverable (Kindle-ready) file per book
  # queued for this device (see Delivery), plus enough reading-state info
  # for the daemon to sync sidecars without extra round-trips.
  #
  # v3 additions (all ignored by older daemons):
  #   items[].thumbnail — Library cover for /mnt/us/system/thumbnails
  #   removals[]        — evictions the daemon should perform and ack
  #   status_url        — where to POST device telemetry after each pass
  #
  # v4 additions (all optional for the reader; daemons accept 3 and 4):
  #   paused            — the owner paused this device; the daemon does nothing
  #   items[]           — a book not yet delivered is omitted while its Kindle
  #                       file still needs preparation (for at most
  #                       PREPARATION_GRACE, then the raw file is listed as
  #                       before), so the daemon normally never downloads the
  #                       raw file and then the prepared one. Exception: a
  #                       text-variant delivery whose AZW3 companion is still
  #                       being built is listed with the file it falls back
  #                       to (BookFile#delivery_path) and re-delivers when the
  #                       companion lands. That applies only to a book already
  #                       delivered: for one the device has not received yet,
  #                       the item is omitted while the companion is pending
  #                       (same bounded PREPARATION_GRACE, measured the same
  #                       way) so the device never downloads the raw file and
  #                       then the companion; after the grace the fallback is
  #                       listed as before.
  #   filenames         — unique per device across items and removals
  #                       (Device#delivery_filenames)
  MANIFEST_VERSION = 4

  # How long an undelivered book waits for its prepared Kindle file before
  # the raw one is offered after all. Preparation can fail for good (a full
  # disk, a corrupt file) or sit behind long conversion jobs; waiting
  # forever would leave the delivery "queued" with no explanation.
  PREPARATION_GRACE = 15.minutes

  def show
    deliveries = current_device.deliveries.active.where(evict_requested_at: nil)
      .includes(book: [ :book_files, :reading_states ])
    books = deliveries.map(&:book).sort_by { |book| book.title.to_s.downcase }
    deliveries_by_book = deliveries.index_by(&:book_id)
    @filenames = current_device.delivery_filenames
    # Web-reader write-back bundles are only offered to a device that opted
    # in (Device#reader_writeback); see Book#latest_reading_state.
    @hidden_state_devices = current_device.reader_writeback? ? [] : Device.web.pluck(:id)

    items = books.filter_map do |book|
      file = book.kindle_file
      next unless file

      # A missing/stale delivery copy heals itself: rebuild in the background
      # (a book already on the device keeps its raw listing meanwhile and
      # re-delivers on the sha change)...
      preparing = file.needs_preparation?
      PrepareKindleFileJob.perform_later(book.id) if preparing

      # ...but do not advertise the raw file of a book the device has not
      # received yet while the prepared copy is on its way: the sha change
      # would make the daemon download twice (and replace a book that may
      # already be open). Already-delivered books stay listed as before, and
      # so does everything once the grace period has run out.
      delivery = deliveries_by_book.fetch(book.id)
      # The grace runs from when preparation became pending: the later of the
      # queueing and the Kindle file's last change (a conversion that lands
      # long after "Send" must not find its grace already used up).
      within_grace = [ delivery.updated_at, file.updated_at ].max > PREPARATION_GRACE.ago
      next if preparing && !delivery.delivered? && within_grace

      # The same wait for a text-variant delivery whose AZW3 companion is not
      # built yet: only a pdf (the one source TextCompanionJob builds from)
      # can have a pending companion; any other file falls back to the
      # "auto" chain for good, so there is nothing to wait for.
      next if delivery.variant == "text" && file.format == "pdf" && !file.text_kindle_usable? &&
        !delivery.delivered? && within_grace

      # This device's own variant choice (Delivery#variant) — passed into
      # delivery_format/filename/size/sha256 so a variant switch alone
      # changes the sha and re-triggers a re-fetch next poll.
      variant = delivery.variant

      # The daemon parses the manifest atomically: one item with a null
      # required field would block every other book and removal. The
      # prepared/OCR/text companions' size and sha columns are nullable, so
      # a half-recorded companion is skipped (and logged) instead.
      filename = @filenames[book.id]
      size = file.delivery_size(variant: variant)
      sha256 = file.delivery_sha256(variant: variant)
      if filename.blank? || size.nil? || sha256.blank?
        skipped("item", book, filename: filename, size: size, sha256: sha256)
        next
      end

      {
        id: book.public_id,
        title: book.title,
        author: book.author,
        series: book.series,
        format: file.delivery_format(variant: variant),
        filename: filename,
        size: size,
        sha256: sha256,
        url: api_v1_book_file_path(public_id: book.public_id, fmt: file.format),
        thumbnail: thumbnail_summary(book, file),
        reading_state: reading_state_summary(book)
      }
    end

    render json: {
      version: MANIFEST_VERSION,
      paused: current_device.paused,
      generated_at: Time.current.to_i,
      items: items,
      removals: removals,
      status_url: api_v1_device_status_path,
      clippings_url: api_v1_clippings_path,
      device_settings: current_device.manifest_settings
    }
  end

  private

  def reading_state_summary(book)
    state = book.reading_states.reject { |s| @hidden_state_devices.include?(s.device_id) }.max_by(&:content_mtime)
    return nil unless state

    {
      mtime: state.content_mtime.to_i,
      sha256: state.sha256,
      size: state.size,
      device_id: state.device_id,
      url: api_v1_book_reading_state_path(public_id: book.public_id)
    }
  end

  # Firmware only shows Library covers for sideloaded EBOK files when a
  # thumbnail named after the file's EXTH ASIN sits in the thumbnail cache
  # (it never auto-generates them for EBOK like it does for PDOC). PDOC
  # thumbnails are named after a device-local uuid we can't know, so those
  # rely on the firmware's own generation.
  def thumbnail_summary(book, file)
    return nil unless book.cover?

    identity = file.cde_identity
    return nil if identity[:asin].blank? || identity[:cde_type] != "EBOK"

    filename = Library::Thumbnails.kindle_filename(identity[:asin], identity[:cde_type])
    return nil unless filename

    { url: api_v1_book_thumbnail_path(public_id: book.public_id), filename: filename }
  end

  def removals
    current_device.deliveries.evict_requested.includes(book: :book_files).filter_map do |delivery|
      book = delivery.book
      # A book delivered before its file was found DRM-protected can still be
      # removed from the device: the file only supplies a name here (the
      # daemon removes by the path it recorded), its bytes are never read.
      file = book.kindle_file || book.protected_kindle_file
      next unless file

      filename = @filenames[book.id]
      if filename.blank?
        skipped("removal", book, filename: filename)
        next
      end

      identity = file.drm_protected? ? {} : file.cde_identity
      thumbnail = identity[:asin].present? ? Library::Thumbnails.kindle_filename(identity[:asin], identity[:cde_type]) : nil
      {
        id: book.public_id,
        delivery_id: delivery.id,
        filename: filename,
        thumbnail_filename: thumbnail,
        reason: delivery.evict_reason,
        ack_url: api_v1_ack_removal_path(delivery)
      }
    end
  end

  def skipped(kind, book, fields)
    missing = fields.select { |_, value| value.blank? }.keys.join(", ")
    Rails.logger.warn(
      "[manifest] skipping #{kind} for book #{book.public_id} on device #{current_device.id}: missing #{missing}"
    )
  end
end
