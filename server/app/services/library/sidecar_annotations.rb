# Highlights, notes and bookmarks read out of a synced `.sdr` sidecar
# (Kindle -> server only), upserted as Annotation rows with source
# "sidecar".
#
# ADDITIVE ONLY, by design: rows are created or enriched (blank fields
# filled), never deleted and never overwritten. The sidecar's annotation
# layout on the Paperwhite 12 is unverified (the real fixtures in
# spec/fixtures/sidecars carry an *empty* annotation cache), so a sidecar
# that no longer contains a row, or a misparse, must not be able to destroy
# data. Nothing here ever writes into a sidecar.
#
# What is extracted (provisional - see .extract): objects whose name is
# "annotation.personal.<highlight|note|bookmark>", anywhere in the KRDS
# tree, that carry at least one position-like string child ("<offset>:<n>").
# Positions are text offsets (the same unit as reading_states.last_position),
# NOT Kindle "locations", so they live in annotations.position_start/
# position_end and are never compared against clippings location numbers.
#
# Only kind, positions and the timestamp are taken. NO text is derived from
# the object: the sidecar carries positions only (the highlighted text lives
# in My Clippings.txt, see Library::Clippings) and which string field would
# hold a note's text is unverified on the PW12, so guessing it would invent
# content. A sidecar annotation is identified by (book, kind, start, end)
# alone.
module Library::SidecarAnnotations
  KIND_PREFIX = "annotation.personal.".freeze
  KINDS = Annotation::KINDS
  POSITION = /\A(\d+):\d+\z/
  # Far above any real book; beyond it the import is truncated and logged.
  MAX_ENTRIES = 5_000
  MAX_TEXT = 20_000
  # Epoch-millisecond window accepted as a timestamp: 2000-01-01 .. 2100-01-01.
  TIME_RANGE_MS = (946_684_800_000..4_102_444_800_000).freeze

  # +text+ is nil for everything .extract produces; it exists so that, once a
  # note field is identified on a real capture, it can enrich a clippings row.
  Entry = Struct.new(:kind, :position_start, :position_end, :text, :added_at, keyword_init: true)

  module_function

  # Reads every KRDS member of the state's bundle; returns the number of
  # annotations created or enriched. Web-device states are skipped (those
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
    upsert(book: state.book, device: state.device, entries: entries.first(MAX_ENTRIES))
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

  def entry_from(kind, node)
    positions = node.children.select { |child| child.type == :string }
      .map { |child| utf8(child.value) }.select { |value| value.match?(POSITION) }
    return nil if positions.empty?

    start = positions.first[POSITION, 1].to_i
    finish = positions.size > 1 ? positions[1][POSITION, 1].to_i : start
    Entry.new(kind: kind, position_start: start, position_end: [ finish, start ].max, added_at: timestamp(node))
  end

  def timestamp(node)
    ms = node.children.find { |child| child.type == :int64 && TIME_RANGE_MS.cover?(child.value) }&.value
    ms && Time.zone.at(ms / 1000)
  end

  def utf8(bytes)
    bytes.dup.force_encoding(Encoding::UTF_8).scrub
  end

  # Creates or enriches; returns how many rows were touched. The book's
  # annotations are loaded once and indexed, so a re-import of an unchanged
  # sidecar costs one query however many annotations it holds.
  def upsert(book:, device:, entries:)
    rows = Annotation.where(book_id: book.id).to_a
    by_position = rows.select { |row| row.source.in?(%w[sidecar clippings]) && row.position_start }
      .index_by { |row| [ row.kind, row.position_start, row.position_end ] }
    claimable = rows.select { |row| row.source == "clippings" && row.position_start.nil? && row.content.present? }
    entries.sum { |entry| upsert_entry(book, device, entry, by_position, claimable) ? 1 : 0 }
  end

  def upsert_entry(book, device, entry, by_position, claimable)
    key = [ entry.kind, entry.position_start, entry.position_end ]
    existing = by_position[key] || claim_clipping(claimable, entry)
    return enrich(existing, entry) if existing

    by_position[key] = Annotation.create!(
      book: book, device: device, source: "sidecar", kind: entry.kind,
      raw_title: book.title, raw_author: book.author,
      position_start: entry.position_start, position_end: entry.position_end,
      content: entry.text, added_at: entry.added_at,
      fingerprint: fingerprint(book, device, entry)
    )
    true
  rescue ActiveRecord::RecordNotUnique
    false # a concurrent import already created it
  end

  # Text matching is only ever used to enrich a clippings row that has no
  # position yet, and each such row is consumed at most once.
  def claim_clipping(claimable, entry)
    return nil if entry.text.blank?

    wanted = normalize(entry.text)
    match = claimable.find { |row| row.kind == entry.kind && normalize(row.content) == wanted }
    claimable.delete(match) if match
    match
  end

  # Fills blanks only; returns true when something was actually added.
  def enrich(annotation, entry)
    changes = {}
    changes[:position_start] = entry.position_start if annotation.position_start.nil?
    changes[:position_end] = entry.position_end if annotation.position_end.nil?
    changes[:content] = entry.text if annotation.content.blank? && entry.text.present?
    changes[:added_at] = entry.added_at if annotation.added_at.nil? && entry.added_at
    return false if changes.empty?

    annotation.update!(changes)
    true
  end

  def fingerprint(book, device, entry)
    Digest::SHA256.hexdigest(
      [ "sidecar", book.id, device.id, entry.kind, entry.position_start, entry.position_end ].join("\n")
    )
  end

  def normalize(text)
    text.to_s.downcase.gsub(/\s+/, " ").strip
  end
end
