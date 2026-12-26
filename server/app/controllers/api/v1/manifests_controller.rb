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
  #
  # Folio Home additions (still version 4, optional for the reader):
  #   items[].home      — { progress_percent, last_read_at, cover,
  #                       cover_large } for the kindled Home page; always
  #                       present on this server, each member nullable. cover
  #                       is { url, sha256, size } of a small grayscale JPEG
  #                       served by api_v1_book_home_cover; cover_large is the
  #                       same for the 480x720 rendition (url ends in
  #                       ?size=large) the hero uses. Both are null for a book
  #                       without a usable cover (a blank page counts as none).
  #   Why not version 5: a version above 4 puts every shipped 0.3.x daemon in
  #   its frozen mode (no downloads, no pushes). Nothing here changes the
  #   meaning of an existing field, and serde ignores the unknown member.
  #
  # Words looked up on the Kindle (still version 4, optional for the reader):
  #   vocabulary_url    — where to PUT the Kindle's vocab.db (see
  #                       VocabulariesController)
  #
  # Reader profiles (still version 4, optional for the reader; see
  # ReaderProfiles):
  #   readers           — [{ id, name, stats, quote }], every user, the
  #                       device's main user first; [] while the device's
  #                       "Reader profiles" switch is off. id is the user id
  #                       as a decimal string. stats is { streak_days,
  #                       week_minutes, finished_year } or null; quote is
  #                       { text, title }, one highlight a day, or null (always
  #                       null unless the device's catalog and its notes
  #                       switch are both on).
  #   default_reader    — the id kindled starts with when nobody was chosen
  #                       on the Kindle (the first of readers); null without
  #                       readers.
  #   items[].home.reader — the id of the book's owner on this device
  #                       (Delivery#owner), null for a shared book or while
  #                       the switch is off.
  #
  # Children (still version 4, optional for the reader; see ChildCatalog):
  #   readers[].child   — true for a child: the Kindle then shows only the
  #                       books that name them in home.children.
  #   items[].home.children — the ids of the children whose catalog holds the
  #                       book, [] for none. Left out while the "Reader
  #                       profiles" switch is off.
  #   leave_code        — SHA-256 (hex) of the four digits that leave a child's
  #                       profile on this Kindle (Device#leave_code_digest);
  #                       null when none are asked for, and while the switch is
  #                       off.
  #
  # Reader positions (still version 4, optional for the reader). A reading
  # state is one reader's (see ReadingState), so every member about reading
  # says whose it is:
  #   items[].reading_state — { mtime, sha256, size, device_id, url } of the
  #                       newest bundle across devices of the book's owner on
  #                       this device, nobody's for a shared book: what a
  #                       daemon that names no reader applies, and what
  #                       GET reading_state serves it. Never another
  #                       reader's.
  #   items[].reading_states — { "<reader id>": { mtime, sha256, size,
  #                       device_id } }: the newest bundle across devices of
  #                       every reader that has one for the book, fetched
  #                       with the header X-Reader-Id. Left out while the
  #                       "Reader profiles" switch is off.
  #   items[].home.progress_percent, last_read_at — the owner's: the newest of
  #                       the owner's states (nobody's for a shared book) and
  #                       the owner's position in the web reader (the device's
  #                       main user's for a shared book).
  #   items[].home.readers — { "<reader id>": { progress_percent,
  #                       last_read_at } }, each reader's own: the newest of
  #                       their states of the book on any device and their
  #                       position in the web reader. A reader with neither
  #                       is not listed; the owner is, like anybody else.
  #                       Left out while the switch is off.
  #
  # The website's place (still version 4, optional for the reader; see
  # Reader::WebPlace):
  #   items[].resume    — { "<reader id>": { position, length, percent, at,
  #                       exact, sha256 } }: where each reader left the book
  #                       on the website, as a byte offset into the text of
  #                       exactly this item's file (sha256 is the item's),
  #                       the length of that text, the percent the website
  #                       shows and when it was saved. exact is false when
  #                       the page itself was not found and the offset only
  #                       goes by the percentage. A reader whose place is not
  #                       worked out for this file is not listed. Left out
  #                       while the "Reader profiles" switch is off, and for a
  #                       daemon that did not report the feature `resume`.
  MANIFEST_VERSION = 4

  # Cover generations (libvips runs) allowed in one manifest request; cached
  # covers are free. Books beyond it get `cover: null` and are done on a
  # later poll, which bounds the latency of the first manifest after deploy.
  HOME_COVER_BUDGET = 12

  # How long an undelivered book waits for its prepared Kindle file before
  # the raw one is offered after all. Preparation can fail for good (a full
  # disk, a corrupt file) or sit behind long conversion jobs; waiting
  # forever would leave the delivery "queued" with no explanation.
  PREPARATION_GRACE = 15.minutes

  def show
    Deliveries::Expiry.reconsider(current_device.deliveries)
    deliveries = current_device.deliveries.active.where(evict_requested_at: nil)
      .includes(book: [ :book_files, :reading_states ])
    books = deliveries.map(&:book).sort_by { |book| book.title.to_s.downcase }
    deliveries_by_book = deliveries.index_by(&:book_id)
    @filenames = current_device.delivery_filenames
    # Web-reader write-back bundles are only offered to a device that opted
    # in (Device#reader_writeback); see Book#latest_reading_state.
    @hidden_state_devices = current_device.reader_writeback? ? [] : Device.web.pluck(:id)
    @home_cover_budget = HOME_COVER_BUDGET
    # Whose in-browser reading counts for each book: its owner's on this
    # device, the device's main user's for a shared book.
    @home_readers = deliveries.to_h { |delivery| [ delivery.book_id, delivery.user_id || current_device.main_user_id ] }
    @reader_profiles = current_device.reader_profiles?
    @children_by_book = ChildCatalog.children_by_book(books.map(&:id)) if @reader_profiles
    # Their positions, in one query for all books, by book and then by user;
    # with reader profiles on, everybody's (home.readers lists each reader's
    # own).
    @resume = @reader_profiles && current_device.resumes?
    web_positions = ReaderPosition.where(book_id: books.map(&:id)).select(
      :id, :book_id, :user_id, :variant, :percent, :updated_at,
      :kindle_position, :kindle_length, :kindle_exact, :kindle_sha256, :kindle_located_for
    )
    web_positions = web_positions.where(user_id: @home_readers.values.compact.uniq) unless @reader_profiles
    @web_positions = web_positions.group_by(&:book_id).transform_values { |list| list.group_by(&:user_id) }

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
      # so does everything once the grace period has run out. The same wait
      # applies to a text-variant delivery whose AZW3 companion is not built
      # yet: only a pdf (the one source TextCompanionJob builds from) can
      # have a pending companion; any other file falls back to the "auto"
      # chain for good, so there is nothing to wait for. Delivery#
      # held_back_for_preparation? decides both, for the Kindle catalog too.
      delivery = deliveries_by_book.fetch(book.id)
      next if delivery.held_back_for_preparation?(file, preparing: preparing)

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

      item = {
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
        reading_state: reading_state_summary(book, delivery),
        home: home_summary(book, delivery)
      }
      item[:reading_states] = reading_state_summaries(book) if @reader_profiles
      item[:resume] = resume_offers(book, file, sha256) if @resume
      item
    end

    render json: {
      version: MANIFEST_VERSION,
      paused: current_device.paused,
      generated_at: Time.current.to_i,
      items: items,
      removals: removals,
      status_url: api_v1_device_status_path,
      clippings_url: api_v1_clippings_path,
      vocabulary_url: api_v1_vocabulary_path,
      device_settings: current_device.manifest_settings
    }.merge(ReaderProfiles.manifest(current_device))
  end

  private

  # The bundle offered to a daemon that names no reader: the newest of the
  # book's owner on this device, nobody's for a shared book.
  def reading_state_summary(book, delivery)
    state = offered_states(book).select { |s| s.user_id == delivery.user_id }.max_by(&:content_mtime)
    return nil unless state

    bundle_summary(state).merge(url: api_v1_book_reading_state_path(public_id: book.public_id))
  end

  # Every reader's newest bundle, by reader id. Nobody's is not in it: it is
  # the `reading_state` of a shared book.
  def reading_state_summaries(book)
    offered_states(book).select(&:user_id).group_by(&:user_id).to_h do |user_id, states|
      [ user_id.to_s, bundle_summary(states.max_by(&:content_mtime)) ]
    end
  end

  # Each reader's place on the website in the file with +sha256+, by reader
  # id. One not worked out yet for the book's Kindle file is asked for here:
  # it is on a later poll.
  def resume_offers(book, file, sha256)
    places = @web_positions.fetch(book.id, {}).values.flatten.select { |place| place.variant == Reader::WebPlace::VARIANT }
    places.each { |place| LocateWebPositionJob.request(place) if Reader::WebPlace.stale?(place, file.delivery_sha256) }
    places.to_h { |place| [ place.user_id.to_s, Reader::WebPlace.offer(place, sha256: sha256) ] }.compact
  end

  def offered_states(book)
    book.reading_states.reject { |s| @hidden_state_devices.include?(s.device_id) }
  end

  def bundle_summary(state)
    { mtime: state.content_mtime.to_i, sha256: state.sha256, size: state.size, device_id: state.device_id }
  end

  # Folio Home data. Progress/last-read are the owner's: the newest of the
  # sidecar states of the book's owner on this device (any device; nobody's
  # for a shared book) and the owner's web-reader position (the device's
  # main user's for a shared book). `readers` holds the same for each reader
  # on their own. The sidecar consent filter (@hidden_state_devices) is
  # deliberately not applied: it decides which sidecar bundle is offered, not
  # a shown number.
  def home_summary(book, delivery)
    states = book.reading_states.group_by(&:user_id)
    web = @web_positions.fetch(book.id, {})
    time, percent = newest_reading(states[delivery.user_id], web[@home_readers[book.id]])

    cover, cover_large = home_cover_summaries(book)
    home = {
      progress_percent: percent,
      last_read_at: time,
      cover: cover,
      cover_large: cover_large,
      reader: @reader_profiles && delivery.user_id ? delivery.user_id.to_s : nil
    }
    if @reader_profiles
      home[:readers] = home_readers_summary(states, web)
      home[:children] = @children_by_book.fetch(book.id, [])
    end
    home
  end

  # Each reader's own progress in a book, by reader id, from the book's
  # sidecar states and web-reader positions (both by user id): readers with a
  # state of their own or a web position, nobody else.
  def home_readers_summary(states, web)
    (states.keys.compact | web.keys).sort.to_h do |user_id|
      time, percent = newest_reading(states[user_id], web[user_id])
      [ user_id.to_s, { progress_percent: percent, last_read_at: time } ]
    end
  end

  # [unix seconds, percent] of the most recent of some sidecar states and web
  # positions (either may be nil); [nil, nil] when there is none.
  def newest_reading(states, positions)
    candidates = Array(states).map { |s| [ s.content_mtime, s.progress_percent ] }
    candidates += Array(positions).map { |pos| [ pos.updated_at, pos.percent ] }
    time, percent = candidates.reject { |at, _| at.nil? }.max_by { |at, _| at }
    [ time&.to_i, percent&.clamp(0, 100)&.round(1) ]
  end

  # [thumbnail, large] announcements; both nil when the book has no usable
  # cover. One generation (both renditions) costs one budget slot.
  def home_cover_summaries(book)
    return [ nil, nil ] unless book.cover?
    return [ nil, nil ] if Library::HomeCovers.known_failure?(book)

    unless Library::HomeCovers.cached?(book)
      return [ nil, nil ] if @home_cover_budget <= 0

      @home_cover_budget -= 1
    end
    small = Library::HomeCovers.summary(book)
    large = small && Library::HomeCovers.summary(book, large: true)
    return [ nil, nil ] unless large

    url = api_v1_book_home_cover_path(public_id: book.public_id)
    [ { url: url }.merge(small), { url: "#{url}?size=large" }.merge(large) ]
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
