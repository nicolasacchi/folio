# Highlights, notes and bookmarks read out of a synced `.sdr` sidecar
# (Kindle -> server only), upserted as Annotation rows. A sidecar bundle is
# one reader's (ReadingState#user), so this is also where an annotation gets
# its reader: My Clippings.txt, the only place with a highlight's text, names
# nobody.
#
# ADDITIVE ONLY, by design: rows are created or enriched (blank fields
# filled), never deleted and never overwritten, and a row that has a reader
# keeps that reader. Only a place is written anew: when the Kindle got another
# version of the book, the same annotation comes back at other positions. A
# sidecar that no longer contains a row, or a misparse, cannot destroy data.
# Nothing here ever writes into a sidecar.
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
  # malformed input - best effort, like Library::SidecarProgress - but does when
  # a row cannot be written: whoever asks must know.
  def import_bundle(state)
    return 0 if state.device.kind == "web" || !File.exist?(state.absolute_path)

    entries = read_entries(state)
    if entries.size > MAX_ENTRIES
      Rails.logger.warn("[sidecar-annotations] book #{state.book_id}: #{entries.size} annotations, importing the first #{MAX_ENTRIES}")
    end
    upsert(book: state.book, device: state.device, user: state.user, entries: entries.first(MAX_ENTRIES),
           version: state.kindle_sha256)
  end

  # Every annotation in the bundle; [] for one that cannot be read. The tar
  # reader says ArgumentError or EOFError of an archive that is broken or cut.
  def read_entries(state)
    Library::SidecarProgress.read_bundle(state.absolute_path).values
      .select { |bytes| Library::Krds.krds?(bytes) }
      .flat_map { |bytes| extract(bytes) }
  rescue Zlib::Error, Gem::Package::Error, ArgumentError, EOFError, Errno::ENOENT => error
    Rails.logger.warn("[sidecar-annotations] book #{state.book_id}: the bundle of state #{state.id} cannot be read: #{error.message}")
    []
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
  # however many annotations it holds. +version+ is the file the entries'
  # positions count in (Annotation#kindle_sha256), nil when nobody knows.
  #
  # An entry is, in this order:
  # - the row of its kind that was made in the same second by the reader or by
  #   nobody (nobody's then becomes the reader's), wherever in the book it is
  #   by now;
  # - the row with its kind and positions that is the reader's or nobody's,
  #   unless those are positions in another version;
  # - the device's clipping of that kind with no positions yet that is the same
  #   annotation (it gets the positions and the reader);
  # - a clipping of the reader's, off by whole hours, whose words stand at the
  #   entry's positions;
  # - a new row of source "sidecar".
  # Another reader's row with the same kind and positions is another
  # annotation: two readers who marked the same passage have a row each.
  def upsert(book:, device:, entries:, user: nil, version: nil)
    known = Known.new(Annotation.where(book_id: book.id).to_a, entries, book, device, user, version)
    entries.sum { |entry| upsert_entry(book, device, user, entry, known) ? 1 : 0 }
  end

  # The annotations of a book, as +user+'s sidecar on +device+ meets them.
  class Known
    def initialize(rows, entries, book, device, user, version)
      @book = book
      @device = device
      @user = user
      @version = version
      @unplaced = rows.select { |row| row.source == "clippings" && row.device_id == device.id && row.position_start.nil? }
      @placed = rows.select { |row| row.source.in?(%w[sidecar clippings]) && row.position_start }
      @at = @placed.index_by { |row| at(row) }
      # The device's own row wins over a copy another one sent.
      @made = @placed.sort_by { |row| row.device_id == device.id ? 1 : 0 }.index_by { |row| made(row) }
      # A second with two annotations of one kind tells neither from the other.
      @unclear = entries.group_by { |entry| [ entry.kind, entry.added_at.to_i ] }.select { |_, same| same.many? }.keys
    end

    attr_reader :version

    # Is a nobody's entry the annotation of a reader already? Their sidecar took
    # the row over, and nobody's is only met again.
    def taken?(entry)
      @user.nil? && timed?(entry) &&
        @placed.any? { |row| row.device_id == @device.id && made(row, nil) == made(entry, nil) }
    end

    def find(entry)
      by_time(entry) || by_place(entry) || Library::SidecarAnnotations.claim_clipping(@unplaced, entry) || by_words(entry)
    end

    def timed?(entry) = entry.added_at.present? && !@unclear.include?([ entry.kind, entry.added_at.to_i ])

    # Does a row whose positions did not change count in this version from now
    # on? Nothing before it changed then, and the version it was made in will be
    # forgotten one day. Not when other words stand there: a Kindle that opened
    # the new file with the old sidecar never moved it. Nor when nobody can say
    # what stood there before.
    def counts_here?(row)
      return false if @version.nil? || row.kindle_sha256 == @version
      return true if row.kindle_sha256.nil?

      here = words(@version, row) or return false
      before = words(row.kindle_sha256, row) || (row.content if row.kind == "highlight")
      before.present? && letters(before) == letters(here)
    end

    def add(row)
      @at[at(row)] = row
      @made[made(row)] = row
    end

    private

    def at(row, user_id = row.user_id) = [ row.kind, row.position_start, row.position_end, user_id ]
    def made(row, user_id = row.user_id) = [ row.kind, row.added_at.to_i, user_id ]

    def by_time(entry)
      return unless timed?(entry)

      @made[made(entry, @user&.id)] || @made.delete(made(entry, nil))
    end

    def by_place(entry)
      row = [ @user&.id, nil ].lazy.filter_map { |reader| @at[at(entry, reader)] }.first
      # The row may have moved on since it was indexed.
      row if row && at(row, nil) == at(entry, nil) && !elsewhere?(row, entry)
    end

    # Equal positions in two versions are two places, unless nothing says that
    # they were made at two times.
    def elsewhere?(row, entry)
      @version && row.kindle_sha256 && @version != row.kindle_sha256 &&
        row.added_at && entry.added_at && row.added_at.to_i != entry.added_at.to_i
    end

    # A clipping parsed in another zone has the sidecar's time but for whole
    # hours, and its Kindle location is of the version it was made in.
    def by_words(entry)
      rows = @placed.select do |row|
        row.source == "clippings" && row.device_id == @device.id && row.kind == "highlight" && entry.kind == "highlight" &&
          [ nil, @user&.id ].include?(row.user_id) && @version && row.kindle_sha256 != @version &&
          Library::SidecarAnnotations.hours_apart(row.added_at, entry.added_at)
      end
      return if rows.empty?

      marked = letters(words(@version, entry))
      Library::SidecarAnnotations.sole_match(rows) { |row| marked.present? && letters(row.content) == marked ? 1 : 0 }
    end

    # What stands at the place of a row or an entry in a version; nil when that
    # one is not known.
    def words(version, place)
      @texts ||= {}
      text = @texts.fetch(version) { @texts[version] = Reader::KindleText.find(@book, version) }
      text&.between(place.position_start, place.position_end || place.position_start)
    end

    def letters(words) = Reader::Anchor.letters_of(words)
  end

  def upsert_entry(book, device, user, entry, known)
    existing = known.find(entry)
    if existing
      changed = enrich(existing, entry, user, known)
      known.add(existing)
      return changed
    end
    return false if known.taken?(entry)

    known.add(Annotation.create!(
      book: book, device: device, user: user, source: "sidecar", kind: entry.kind,
      raw_title: book.title, raw_author: book.author,
      position_start: entry.position_start, position_end: entry.position_end, kindle_sha256: known.version,
      content: entry.text, added_at: entry.added_at,
      fingerprint: known.timed?(entry) ? fingerprint(book, device, user, entry) : place_fingerprint(book, device, user, entry)
    ))
    true
  rescue ActiveRecord::RecordNotUnique
    false # a concurrent import already created it
  rescue ActiveRecord::RecordInvalid => error
    # The same, or one without a time that nobody's sidecar still holds after a
    # reader's took it.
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

  # Fills blanks and follows a move; returns true when something was actually
  # changed.
  def enrich(annotation, entry, user, known)
    changes = {}
    if [ annotation.position_start, annotation.position_end ] != [ entry.position_start, entry.position_end ]
      changes.update(position_start: entry.position_start, position_end: entry.position_end, kindle_sha256: known.version)
      # The place in the fingerprint is another annotation's now.
      if annotation.source == "sidecar" && annotation.position_start && annotation.added_at
        changes[:fingerprint] = fingerprint(annotation.book, annotation.device, annotation.user, annotation)
      end
    elsif known.counts_here?(annotation)
      changes[:kindle_sha256] = known.version
    end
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

  # What an annotation is known by: the second it was made in, which stays when
  # it moves to another version of the book.
  def fingerprint(book, device, user, entry)
    digest([ "sidecar", book.id, device.id, entry.kind, "made", entry.added_at.to_i ], user)
  end

  # The same for one that has no time of its own, and what every row was known
  # by before versions. Nobody's row has no reader in it.
  def place_fingerprint(book, device, user, entry)
    digest([ "sidecar", book.id, device.id, entry.kind, entry.position_start, entry.position_end ], user)
  end

  def digest(parts, user)
    parts.push("reader", user.id) if user
    Digest::SHA256.hexdigest(parts.join("\n"))
  end

  def normalize(text)
    text.to_s.downcase.gsub(/\s+/, " ").strip
  end
end
