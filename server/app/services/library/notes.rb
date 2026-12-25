# The highlights and notes of one reader in the books that other programs sent
# (Api::V1::LibraryController), as those programs read them: one item for each
# passage, whichever rows are about it.
#
# On a Kindle a note is a row of its own, beside the row of the passage it was
# typed at; it ends where the passage ends. And a highlight can have two rows, one
# from My Clippings.txt and one from the sidecar, where nothing said for sure
# that they were one (Library::SidecarAnnotations). Here they are one item.
#
# An item is known by the id of its first row, which never changes: not when the
# row moves with the book to a new file, and not when its words arrive later.
class Library::Notes
  KINDS = %w[highlight note].freeze
  # The most characters of the text on either side of a passage.
  CONTEXT = 100
  # Raised when an item changes its shape, so that every program reads them all
  # again.
  SHAPE = 1

  # +rev+ changes when an item appears, changes, goes or is withheld. It can also
  # change when none did. "" when nothing is known of the notes at the moment.
  Summary = Data.define(:book, :count, :rev)

  class << self
    # A Summary of every book that was sent. This is asked every few minutes: a
    # rev is made of the rows' own times and places, never of a text, and what
    # may need one (the count) is kept as long as the rev stays.
    def library(reader)
      # A range, not "IS NOT NULL", which SQLite does not look up in an index.
      sent = Book.where("import_key > ''")
      revs = revs(reader, sent)
      known = Rails.cache.read_multi(*revs.keys.map { |id| cache_key(reader, id) })
      sent.select(:id, :public_id, :import_key, :title).sort_by(&:id).map do |book|
        rev = revs[book.id]
        next Summary.new(book: book, count: 0, rev: rev) unless revs.key?(book.id)

        Summary.new(book: book, **counted(book, reader, rev, known[cache_key(reader, book.id)]))
      end
    end

    # The reader's own rows, and nobody's in a book that is or was theirs on a
    # Kindle, or that they opened on the website, as in ReaderProfiles.highlights.
    # But what is read here leaves Folio, so nobody's are left out as soon as
    # somebody else has the book too, or a Kindle has it, or its bookmark, for
    # everybody: they could be another reader's. Those of the website always are:
    # who made them signed in, and their account is gone.
    def rows(reader)
      rows = Annotation.where(kind: KINDS)
      theirs = [ Delivery, ReaderPosition ].map { |model| model.where(user_id: reader.id).select(:book_id) }
      others = [ Delivery, ReaderPosition, ReadingState ].map { |model| model.where.not(user_id: reader.id).select(:book_id) }
      others.push(Delivery.shared.select(:book_id), ReadingState.where(user_id: nil).select(:book_id))
      nobodys = rows.where(user_id: nil).where.not(source: "web")
      nobodys = nobodys.where(book_id: theirs.first).or(nobodys.where(book_id: theirs.last))
      others.each { |books| nobodys = nobodys.where.not(book_id: books) }
      rows.where(user_id: reader.id).or(nobodys)
    end

    private

    def cache_key(reader, book_id) = [ "library-notes", SHAPE, reader.id, book_id ].join("/")

    # { count:, rev: } of one book. known: the same from the last time. A book
    # whose notes cannot be read says what it said then, and does not keep the
    # others from being listed.
    def counted(book, reader, rev, known)
      return known if known && known[:rev] == rev

      { count: new(book, reader).count, rev: rev }.tap do |summary|
        Rails.cache.write(cache_key(reader, book.id), summary, expires_in: 90.days)
      end
    rescue StandardError => error
      Rails.logger.error("library notes: book #{book.id} cannot be read: #{error.class}: #{error.message}")
      known || { count: 0, rev: "" }
    end

    # The rows without a book: it was deleted, or nobody knows yet which one a
    # clipping is from. They come back to a book when it is sent again.
    def without_book(reader)
      Annotation.where(kind: KINDS, book_id: nil, user_id: [ reader.id, nil ]).order(:id).pluck(:id)
    end

    # { book id => rev } of the books with rows; any other book has the default.
    # The Kindle files count: they are where the words around a passage are read,
    # and its share of the book.
    def revs(reader, sent)
      without_book = digest(without_book(reader))
      nobodys = Annotation.where(kind: KINDS, user_id: nil, book_id: sent.select(:id)).order(:id).pluck(:book_id, :id)
        .group_by(&:first)
      marks = rows(reader).where(book_id: sent.select(:id)).order(:id)
        .pluck(:book_id, :id, :updated_at, :position_start, :position_end, :kindle_sha256).group_by(&:first)
      files = BookFile.where(book_id: marks.keys | nobodys.keys, format: Book::KINDLE_FORMATS).order(:id)
        .pluck(:book_id, :sha256, :prepared_sha256).group_by(&:first)
      revs = Hash.new(digest([ [], [], nil, without_book ]))
      (marks.keys | nobodys.keys).each_with_object(revs) do |book_id, revs|
        list = marks.fetch(book_id, []).map { |_book, id, updated_at, *place| [ id, updated_at.iso8601(6), *place ] }
        withheld = nobodys.fetch(book_id, []).map(&:last) - list.map(&:first)
        revs[book_id] = digest([ list, withheld, files[book_id], without_book ])
      end
    end

    def digest(facts) = Digest::SHA256.hexdigest([ SHAPE, facts ].to_json).first(16)
  end

  def initialize(book, reader)
    @book = book
    @reader = reader
    @texts = {}
  end

  def count = passages.size

  # Every item, the oldest first.
  def list
    passages.sort_by { |passage| [ passage.made_at, passage.first.id ] }.map { |passage| facts(passage) }
  end

  # The ids of what is there and is not given now: nobody's rows in a book that
  # somebody else has too, rows whose words are not known, not yet or not any
  # more, and rows without a book, which can be of this one before it was deleted
  # and sent again. An id that is neither here nor in the list is of a note that
  # is gone.
  def withheld
    ids = Annotation.where(book_id: [ @book.id, nil ], kind: KINDS, user_id: [ @reader.id, nil ]).order(:id).pluck(:id)
    (ids - passages.flat_map(&:ids)).map(&:to_s)
  end

  private

  # What is known of one passage. +rows+ are the ones about it, the first being
  # the one that names it; +lead+ is the start of +text+ that comes before the
  # first row's place (see #around_note).
  class Passage
    attr_reader :rows, :text, :lead, :note

    def self.time(row) = row.added_at || row.created_at

    def self.letters(text) = Reader::Anchor.letters_of(text).presence || text

    def initialize(row, text, lead: "")
      @rows = [ row ]
      @text = text
      @lead = lead
      @notes = []
    end

    # Of every row that is in this item.
    def ids = (rows + @notes).map(&:id)

    def first = rows.first
    def made_at = self.class.time(first)
    # The row that says where in the Kindle's file the passage is.
    def placed = rows.find(&:position_start)

    # The Kindle locations of its start and its end. Those of a clipping stay as
    # they were when the book is replaced, so they come before a counted one.
    def locations
      row = rows.find(&:location_start)
      return [ row.location_start, row.location_end || row.location_start ] if row
      return unless placed

      [ placed.position_start, placed.position_end ].map { |position| Library::SidecarAnnotations.location(position) }
    end

    # Notes come oldest first: one that was edited on the Kindle is there again,
    # and the last is what it says now.
    def annotate(row, text)
      @notes << row
      @note = text
      @noted_at = [ *@noted_at, row.location_start ].compact
    end

    # Was a note at this location already found to be about this passage?
    def noted_at?(location) = Array(@noted_at).include?(location)

    # Is this other highlight, made at the same place or in the same second, the
    # same one? Two with a place in the file are when it is one place. A clipping
    # is by its words, which can be a little shorter or longer than the ones read
    # between two offsets.
    def same?(row, words)
      other = placed
      if other && row.position_start
        return %i[position_start position_end kindle_sha256].all? { |field| other[field] == row[field] }
      end

      shorter, longer = [ self.class.letters(text), self.class.letters(words) ].sort_by(&:length)
      other || row.position_start ? longer.include?(shorter) : longer == shorter
    end
  end
  private_constant :Passage

  def passages
    @passages ||= begin
      web, kindle = self.class.rows(@reader).where(book_id: @book.id).order(:id).partition { |row| row.source == "web" }
      highlights, notes = kindle.partition { |row| row.kind == "highlight" }
      on_the_web(web) + with_notes(marked(highlights), notes)
    end
  end

  # A row of the website holds the passage and what was typed about it.
  def on_the_web(rows)
    rows.filter_map do |row|
      text = clean(row.content)
      next if text.empty?

      Passage.new(row, text).tap { |passage| passage.annotate(row, clean(row.note)) if row.note.present? }
    end
  end

  # The Kindle's highlights whose words are known.
  def marked(rows)
    near = Hash.new { |all, key| all[key] = [] }
    rows.each_with_object([]) do |row, found|
      words = clean(row.content.presence || between(row))
      next if words.empty?

      passage = Passage.new(row, words)
      keys = [ passage.locations, row.added_at&.to_i ].compact
      if (same = keys.flat_map { |key| near[key] }.find { |other| other.same?(row, words) })
        same.rows << row
      else
        found << same = passage
      end
      keys.each { |key| near[key] |= [ same ] }
    end
  end

  # Puts each typed note to its passage: the one with the same end in the file,
  # else (one of them has no place in it yet, or not in the same version) the
  # one at the same location. One with a place but no highlight gets the words it
  # was typed at. Any other waits for its place.
  def with_notes(passages, rows)
    placed, loose = rows.select { |row| row.content.present? }.sort_by { |row| [ Passage.time(row), row.id ] }
      .partition(&:position_start)
    by_end = passages.select(&:placed).index_by { |passage| end_of(passage.placed) }

    placed.each do |row|
      passage = by_end[end_of(row)] || nearest(passages, row)
      if passage.nil? && (passage = around_note(row))
        passages << by_end[end_of(row)] = passage
      end
      passage&.annotate(row, clean(row.content))
    end
    loose.each { |row| nearest(passages, row)&.annotate(row, clean(row.content)) }
    passages
  end

  def end_of(row) = [ row.kindle_sha256, row.position_end ]

  # A note stands at the last word of its passage, so the passage ends in the
  # note's location or in the next one. Of several, the one that has the note
  # there already (this is the note edited), else the one made closest in time.
  def nearest(passages, row)
    at = row.location_start || (row.position_start && Library::SidecarAnnotations.location(row.position_start))
    return unless at

    candidates = passages.select do |passage|
      next if row.position_start && passage.placed && passage.placed.kindle_sha256 == row.kindle_sha256

      from, to = passage.locations
      from && from <= at && to.between?(at, at + 1)
    end
    candidates.min_by { |passage| [ passage.noted_at?(at) ? 0 : 1, (Passage.time(row) - passage.made_at).abs ] }
  end

  # A note whose highlight nobody told us about: the sentence it was typed in, up
  # to where the note ends. The one that was saved stays when the note stands
  # beside other words now, or the text of its file is gone. nil when neither is
  # known.
  def around_note(row)
    lead, words = text(row)&.sentence(row.position_start, row.position_end || row.position_start)
    here = clean("#{lead}#{words}")
    saved = clean(row.passage)
    return Passage.new(row, saved) if saved.present? && saved != here

    Passage.new(row, here, lead: lead) if here.present?
  end

  def between(row)
    text(row)&.between(row.position_start, row.position_end || row.position_start) if row.position_start
  end

  # The text the row's place counts in; for one without a place, the text the
  # book has on a Kindle now.
  def text(row)
    version = row.kindle_sha256 if row.position_start
    @texts.fetch(version) { @texts[version] = Reader::KindleText.find(@book, version) }
  end

  def facts(passage)
    { id: passage.first.id.to_s, kind: passage.note ? "note" : "highlight", text: passage.text, before: "", after: "",
      note: passage.note, made_at: passage.made_at.utc.iso8601, share: nil,
      where: passage.first.source == "web" ? "web" : "kindle" }.merge(surroundings(passage))
  end

  # What stands around the passage and how far into the book it is. A passage
  # without a place in the Kindle's file is looked for by its words; where they
  # are not found, or twice, nothing is said.
  def surroundings(passage)
    row = passage.placed || passage.first
    text = text(row) or return {}
    start = row.position_start || text.locate(exact: passage.text) or return {}

    around = text.around(start)
    after = row.position_start ? text.around(row.position_end || start).values_at(:exact, :after).join : following(around, passage.text)
    before = around[:before].delete_suffix(passage.lead)
    { before: within(clean(before).reverse).reverse, after: within(clean(after)), share: text.share(start).round(4) }
  end

  # As many whole words as CONTEXT takes.
  def within(text) = text.truncate(CONTEXT, separator: " ", omission: "")

  # The words after a passage that starts at the snippet +around+, when they are
  # still in it.
  def following(around, passage)
    words = around.values_at(:exact, :after).join
    words.start_with?(passage) ? words.delete_prefix(passage) : ""
  end

  def clean(text) = Annotations::Export.clean(text)
end
