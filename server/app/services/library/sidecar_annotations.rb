# Highlights, notes and bookmarks read out of a synced `.sdr` sidecar
# (Kindle -> server only), upserted as Annotation rows. A sidecar bundle is
# one reader's (ReadingState#user), so this is also where an annotation gets
# its reader: My Clippings.txt, the only place with a highlight's text, names
# nobody.
#
# ADDITIVE ONLY, by design: rows are created or enriched (blank fields
# filled), never deleted and never overwritten, and a row that has a reader
# keeps that reader. A sidecar that no longer contains a row, or a misparse,
# cannot destroy data. Nothing here ever writes into a sidecar.
#
# What is extracted: objects named "annotation.personal.<highlight|note|
# bookmark>", anywhere in the KRDS tree. On the Paperwhite 12 (firmware
# 5.18.5; spec/fixtures/sidecars/pw12_*.azw3r are captures) they sit in the
# `.azw3r` member under annotation.cache.object, and their children are, in
# order: string start position, string end position, int64 created, int64
# modified (both epoch milliseconds), the string "0\uFFFC0", and for a note
# one more string with its text. A position is a text offset (the same unit
# as reading_states.last_position) written as plain decimal ("8251"); the
# "<offset>:<n>" form is read too.
#
# Only kind, positions and the created time are taken. NO text is taken from
# the sidecar: a highlight's text is not in it at all, so text comes from My
# Clippings.txt for every kind (see Library::Clippings).
#
# A sidecar entry and a clipping are the same annotation when they are of the
# same book, device and kind and were made in the same second (a clipping's
# time has no milliseconds). Clippings parsed in another zone than the
# Kindle's are off by whole hours: those are the same annotation only when
# the clipping's Kindle location also agrees with the entry's positions
# (location = position / 150 + 1). Where two candidates fit equally well
# neither is taken: an annotation is never given to a reader on a guess.
module Library::SidecarAnnotations
  KIND_PREFIX = "annotation.personal.".freeze
  KINDS = Annotation::KINDS
  # Nine digits are far above any book's text length and fit the column.
  POSITION = /\A(\d{1,9})(?::\d+)?\z/
  # Text offsets in one Kindle location.
  LOCATION_SPAN = 150
  # The widest gap between two zones' wall clocks.
  MAX_ZONE_HOURS = 14
  # Far above any real book; beyond it the import is truncated and logged.
  MAX_ENTRIES = 5_000
  # Epoch-millisecond window accepted as a timestamp: 2000-01-01 .. 2100-01-01.
  TIME_RANGE_MS = (946_684_800_000..4_102_444_800_000).freeze

  # +added_at+ is the created time cut to the second. +text+ is nil for
  # everything .extract produces; a caller that knows an entry's text may set
  # it, and it then enriches a clippings row with the same text.
  Entry = Struct.new(:kind, :position_start, :position_end, :text, :added_at, keyword_init: true)

  module_function

  # Reads every KRDS member of the state's bundle as the annotations of the
  # state's reader (nobody's for a state with no reader); returns the number
  # of annotations created or enriched. Web-device states are skipped (those
  # bundles are rewrites of a Kindle's own sidecar). Never raises on
  # malformed input - best effort, like Library::SidecarProgress.
  def import_bundle(state)
    return 0 if state.device.kind == "web" || !File.exist?(state.absolute_path)

    entries = Library::SidecarProgress.read_bundle(state.absolute_path).values
      .select { |bytes| Library::Krds.krds?(bytes) }
      .flat_map { |bytes| extract(bytes) }
    if entries.size > MAX_ENTRIES
      Rails.logger.warn("[sidecar-annotations] book #{state.book_id}: #{entries.size} annotations, importing the first #{MAX_ENTRIES}")
    end
    upsert(book: state.book, device: state.device, user: state.user, entries: entries.first(MAX_ENTRIES))
  rescue Zlib::Error, Gem::Package::Error, Errno::ENOENT
    0
  end

  # → array of Entry from one KRDS blob ([] when it does not parse).
  def extract(bytes)
    document = Library::Krds.parse(bytes)
    entries = []
    document.objects.each { |node| collect(node, entries) }
    entries
  rescue Library::Krds::Error
    []
  end

  def collect(node, entries)
    return unless node.object?

    kind = node.name.to_s.delete_prefix(KIND_PREFIX) if node.name.to_s.start_with?(KIND_PREFIX)
    if kind.in?(KINDS) && (entry = entry_from(kind, node))
      entries << entry
    end
    node.children.each { |child| collect(child, entries) }
  end

  # The first two string children are the positions; an object whose first
  # string is not one is not read, and one without a second position ends
  # where it starts.
  def entry_from(kind, node)
    first, second = node.children.lazy.select { |child| child.type == :string }.first(2)
      .map { |child| utf8(child.value)[POSITION, 1]&.to_i }
    return nil unless first

    Entry.new(kind: kind, position_start: first, position_end: [ second || first, first ].max, added_at: timestamp(node))
  end

  # The created time: the first of the two int64 times.
  def timestamp(node)
    ms = node.children.find { |child| child.type == :int64 && TIME_RANGE_MS.cover?(child.value) }&.value
    ms && Time.zone.at(ms / 1000)
  end

  def utf8(bytes)
    bytes.dup.force_encoding(Encoding::UTF_8).scrub
  end

  # Creates or enriches the annotations of +user+ (nil: nobody's) in +book+;
  # returns how many rows were touched. The book's annotations are loaded
  # once and indexed, so a re-import of an unchanged sidecar costs one query
  # however many annotations it holds.
  #
  # An entry is, in this order: the row with its kind and positions that is
  # the reader's or nobody's (nobody's then becomes the reader's); else the
  # device's clipping of that kind with no positions yet that is the same
  # annotation (it gets the positions and the reader); else a new row of
  # source "sidecar". Another reader's row with the same kind and positions
  # is another annotation: two readers who marked the same passage have a row
  # each.
  def upsert(book:, device:, entries:, user: nil)
    rows = Annotation.where(book_id: book.id).to_a
    placed = rows.select { |row| row.source.in?(%w[sidecar clippings]) && row.position_start }
      .index_by { |row| [ row.kind, row.position_start, row.position_end, row.user_id ] }
    unplaced = rows.select { |row| row.source == "clippings" && row.device_id == device.id && row.position_start.nil? }
    entries.sum { |entry| upsert_entry(book, device, user, entry, placed, unplaced) ? 1 : 0 }
  end

  def upsert_entry(book, device, user, entry, placed, unplaced)
    key = [ entry.kind, entry.position_start, entry.position_end ]
    existing = placed[[ *key, user&.id ]] || placed.delete([ *key, nil ]) || claim_clipping(unplaced, entry)
    placed[[ *key, user&.id ]] = existing || Annotation.create!(
      book: book, device: device, user: user, source: "sidecar", kind: entry.kind,
      raw_title: book.title, raw_author: book.author,
      position_start: entry.position_start, position_end: entry.position_end,
      content: entry.text, added_at: entry.added_at,
      fingerprint: fingerprint(book, device, user, entry)
    )
    existing ? enrich(existing, entry, user) : true
  rescue ActiveRecord::RecordNotUnique
    false # a concurrent import already created it
  rescue ActiveRecord::RecordInvalid => error
    # The entry's own row exists under this fingerprint with another reader:
    # nobody's row that a reader's sidecar took, met again in nobody's.
    raise unless error.record.errors.of_kind?(:fingerprint, :taken)

    false
  end

  # The clipping with no positions yet that this entry is: the one that is
  # the same annotation by time and place, else (for an entry that carries a
  # text) one with the same text. Each such row is taken at most once.
  def claim_clipping(unplaced, entry)
    match = sole_match(unplaced) { |row| row.kind == entry.kind ? likeness(row, entry) : 0 }
    if match.nil? && entry.text.present?
      wanted = normalize(entry.text)
      match = unplaced.find { |row| row.kind == entry.kind && row.content.present? && normalize(row.content) == wanted }
    end
    unplaced.delete(match) if match
    match
  end

  # Fills blanks only; returns true when something was actually added.
  def enrich(annotation, entry, user)
    changes = {}
    changes[:position_start] = entry.position_start if annotation.position_start.nil?
    changes[:position_end] = entry.position_end if annotation.position_end.nil?
    changes[:content] = entry.text if annotation.content.blank? && entry.text.present?
    changes[:added_at] = entry.added_at if annotation.added_at.nil? && entry.added_at
    changes[:user_id] = user.id if annotation.user_id.nil? && user
    return false if changes.empty?

    annotation.update!(changes)
    true
  end

  # How surely a clipping and a sidecar annotation of the same book, device
  # and kind are one annotation: 2 when made in the same second, 1 when
  # whole hours apart at the same Kindle location, 0 when they are not.
  # +clipping+ answers added_at, kind, location_start and location_end;
  # +marked+ answers added_at, position_start and position_end. Either may be
  # an Annotation row or a parsed entry.
  def likeness(clipping, marked)
    case hours_apart(clipping.added_at, marked.added_at)
    when nil then 0
    when 0 then 2
    else same_place?(clipping, marked) ? 1 : 0
    end
  end

  # Whole hours between two times cut to the second, 0 for the same second;
  # nil when either is unknown or they are not whole hours apart within
  # MAX_ZONE_HOURS.
  def hours_apart(one, other)
    return nil unless one && other

    seconds = (one.to_i - other.to_i).abs
    seconds / 3600 if (seconds % 3600).zero? && seconds <= MAX_ZONE_HOURS * 3600
  end

  # A clipping names the locations of its start and, for a highlight, of its
  # end ("location 43-47"; one number when both are the same).
  def same_place?(clipping, marked)
    return false unless marked.position_start && clipping.location_start == location(marked.position_start)

    clipping.kind != "highlight" || (clipping.location_end || clipping.location_start) == location(marked.position_end)
  end

  # The Kindle location of a text offset.
  def location(position) = position / LOCATION_SPAN + 1

  # The candidate the block grades highest, nil when it grades none above 0
  # or two equally.
  def sole_match(candidates)
    best = nil
    grade = 0
    tied = false
    candidates.each do |candidate|
      found = yield(candidate)
      if found > grade
        best = candidate
        grade = found
        tied = false
      elsif found == grade && found.positive?
        tied = true
      end
    end
    best unless tied
  end

  # Nobody's row keeps the fingerprint sidecar rows had before annotations
  # had readers; a reader's row adds the reader, so two readers' rows for the
  # same passage on one device are two fingerprints.
  def fingerprint(book, device, user, entry)
    parts = [ "sidecar", book.id, device.id, entry.kind, entry.position_start, entry.position_end ]
    parts.push("reader", user.id) if user
    Digest::SHA256.hexdigest(parts.join("\n"))
  end

  def normalize(text)
    text.to_s.downcase.gsub(/\s+/, " ").strip
  end
end
