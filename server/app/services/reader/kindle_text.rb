# The text of one version of a book as a Kindle has it: the words at an offset
# of a sidecar, and where an offset of this version lies in another one.
#
# A sidecar's offsets count in the very file the Kindle holds, and a book can
# be replaced (Library::Import) long before the Kindle that holds it says how
# far it was read. So the text of a file is kept when the file goes (.keep),
# under storage/ by its checksum, for half a year. A book that is never
# replaced, or was never sent to a Kindle, has none.
class Reader::KindleText
  # How many versions of one book are kept that nothing names. One replacement
  # makes two, the conversion and the copy prepared from it, so this is thirty
  # replacements: a book that keeps itself up to date can have as many while a
  # Kindle is away. A version a Kindle was last handed, or that a reading state,
  # a highlight or a note counts in, is kept beside these. They are compressed
  # texts without pictures, a few hundred kilobytes for a novel, and none stays
  # longer than KEPT_FOR after it was replaced: that is what bounds the disk.
  KEPT = 60
  KEPT_FOR = 180.days
  HALVES = %i[kf8 mobi6].freeze
  SHA256 = /\A\h{64}\z/

  SENTENCE_END = /[.!?…]["'»”’)\]]*\s+/

  # What reading a file can fail with.
  UNREADABLE = [ Library::Mobi::Unsupported, SystemCallError, Zlib::Error ].freeze

  # A passage that goes on for this many letters as it was is the same one.
  SAME = 40
  # A marked passage this long that is in the other version is that passage,
  # wherever it stands; a shorter one only where it is expected or when there
  # is no second one.
  MARK = 40
  SHORT_MARK = 16

  # Where a place went. how: "same" (the same words are there), "near" (they
  # are gone, the nearest unchanged passage is) or "share" (as far into the
  # book as before).
  Place = Struct.new(:at, :how)

  class << self
    def root = Library.base_root.join("kindle_texts")

    # The text of the version +sha256+ of the book; nil when nobody knows it
    # any more, when it cannot be read, or when it has no words a Kindle counts
    # in (a PDF): a text that is not there must never look like one whose words
    # are gone. Without a checksum: the file a Kindle is given now. half: which
    # text of a joint file, nil for the one a Kindle opens (see Library::Mobi).
    #
    # The kept text comes first: a file is replaced a moment before its row says
    # so, and by then the old text is kept.
    def find(book, sha256 = nil, half: nil)
      sha256 = sha256.presence || book.kindle_file&.delivery_sha256
      return nil unless SHA256.match?(sha256.to_s)

      readable { kept(book, sha256, half) } || readable { in_library(book, sha256, half) }
    end

    # To be called before a file of the book goes that Kindles may have:
    # +path+ with the checksum +sha256+. counted_in: the version Kindles were
    # given until now, which need not be this file; see .settle.
    def keep(book_file, path:, sha256:, counted_in: sha256)
      book = book_file.book
      return if book_file.drm_protected? || !book.deliveries.exists?

      settle(book, counted_in) if counted_in
      return unless Library.sha256(path) == sha256

      HALVES.each { |half| write(kept_path(book, sha256, half), path, half) }
      prune(book)
    rescue SystemCallError => error
      # Never in the way of the new version.
      Rails.logger.warn("kindle text: the old text of #{book.public_id} is not kept: #{error.message}")
    end

    # What the Kindles sent without saying which version it counts in counts in
    # +sha256+, and from now on says so.
    def settle(book, sha256)
      [ ReadingState, Annotation.where.not(position_start: nil) ].each do |rows|
        rows.where(book_id: book.id, kindle_sha256: nil).update_all(kindle_sha256: sha256)
      end
      save_words(book, sha256)
    end

    # A highlight's words are not in the sidecar, nor is the sentence a note was
    # typed in. Those the clippings have not brought are taken from the text
    # while it is there.
    def save_words(book, sha256)
      rows = Annotation.where(book_id: book.id, kindle_sha256: sha256).where.not(position_start: nil)
      rows = rows.where(kind: "highlight", content: [ nil, "" ]).or(rows.where(kind: "note", passage: nil)).to_a
      text = find(book, sha256) if rows.any?
      return unless text

      rows.each do |row|
        place = [ row.position_start, row.position_end || row.position_start ]
        field, words = row.kind == "note" ? [ :passage, text.sentence(*place)&.join ] : [ :content, text.between(*place) ]
        row.update!(field => words.truncate_bytes(Library::Clippings::MAX_CONTENT, omission: "")) if words
      end
    end

    # What is too old, too much or of a book that is gone. The indexes made of
    # these texts and of every other one are made again when they are needed.
    def sweep
      root.glob("*").each do |dir|
        book = Book.find_by(public_id: dir.basename.to_s)
        book ? prune(book) : FileUtils.rm_rf(dir)
      end
      Reader::Anchor.forget_unused
    end

    private

    def readable
      text = yield
      text if text&.letters?
    rescue *UNREADABLE
      nil
    end

    def in_library(book, sha256, half)
      file = book.usable_files.find do |candidate|
        [ candidate.sha256, candidate.prepared_sha256, candidate.text_kindle_sha256 ].include?(sha256)
      end
      return nil unless file

      path = if file.sha256 == sha256 then file.absolute_path
      elsif file.prepared_sha256 == sha256 then file.prepared_absolute_path
      else file.text_kindle_absolute_path
      end
      length = Library::Mobi.text_length(path, half: half)
      return nil unless length&.positive?

      new(sha256, half, length) do
        markup = Library::Mobi.raw_text(path, half: half)
        # Another file may have come to stand there.
        raise Library::Mobi::Unsupported, "#{path} is another version" unless Library.sha256(path) == sha256

        markup
      end
    end

    def kept(book, sha256, half)
      found = (half ? [ half ] : HALVES).find { |name| kept_path(book, sha256, name).file? }
      return nil unless found

      path = kept_path(book, sha256, found)
      # A gzip file ends with the length of what is in it.
      length = File.binread(path, 4, path.size - 4).unpack1("V")
      new(sha256, half, length) { Zlib::GzipReader.open(path.to_s, &:read) }
    end

    def kept_path(book, sha256, half) = root.join(book.public_id, "#{sha256}-#{half}.gz")

    def write(target, path, half)
      return FileUtils.touch(target) if target.file?

      text = Library::Mobi.raw_text(path, half: half)
      return if text.empty?

      FileUtils.mkdir_p(target.dirname)
      scratch = "#{target}.tmp"
      Zlib::GzipWriter.open(scratch) { |gzip| gzip.write(text) }
      File.rename(scratch, target)
    rescue Library::Mobi::Unsupported
      nil
    end

    def prune(book)
      versions = root.join(book.public_id).glob("*").group_by { |path| path.basename.to_s[/\A\h+/] }
      return if versions.empty?

      in_use = [ ReadingState, Annotation ].flat_map { |rows| rows.where(book_id: book.id).distinct.pluck(:kindle_sha256) }
      in_use.concat(Delivery.active.where(book_id: book.id).pluck(:delivered_sha256))
      replaced_at = versions.transform_values { |paths| paths.map(&:mtime).max }
      named, others = versions.keys.select { |sha256| replaced_at[sha256] > KEPT_FOR.ago }
                              .partition { |sha256| in_use.include?(sha256) }
      versions.except(*named, *others.max_by(KEPT) { |sha256| replaced_at[sha256] }).each do |sha256, paths|
        save_words(book, sha256)
        FileUtils.rm_f(paths)
      end
    end
  end

  attr_reader :sha256, :length

  # The block gives the markup when the index has to be made.
  def initialize(sha256, half, length, &markup)
    @sha256 = sha256
    @half = half
    @length = length
    @markup = markup
    @runs = {}
  end

  # Is there anything to find a place by?
  def letters? = !letters.empty?

  # The words from one offset up to another, whole ones, or nil when there are
  # none.
  def between(from, to)
    first, last = whole_words(from, to)
    text(first, last).squish.presence if first
  end

  # The sentence up to a place, as [ what comes before the place, the words of
  # the place itself ]; nil when there are none.
  def sentence(from, to)
    words = between(from, to) or return
    # A place inside a word: +words+ has all of it.
    twice = character_from(from) - whole_words(from, to).first
    before = around(from)[:before].then { |text| text[0, text.length - twice].to_s }
    last_end = before.rindex(SENTENCE_END)
    [ last_end ? before[last_end..].sub(SENTENCE_END, "") : before, words ]
  end

  # { exact:, before:, after: } around an offset, see Anchor.snippet_at.
  def around(offset) = Reader::Anchor.snippet_in(index, offset)

  # How far into the book an offset is, 0.0 to 1.0.
  def share(offset) = (offset.to_f / length).clamp(0.0, 1.0)

  # The offset of a passage as .around gives it, or nil when it is not there or
  # nothing says which of several it is.
  def locate(snippet)
    exact, before, after = snippet.symbolize_keys.values_at(:exact, :before, :after)
    Reader::Anchor.locate_in(index, exact, before: before, after: after)
  end

  # The Place in +other+ of an offset in this version.
  def move_offset(offset, to:)
    return Place.new(offset, "same") if to.sha256 == sha256

    letter = letter_from(offset) || letters.bytesize - 1
    return Place.new((share(offset) * to.length).round.clamp(0, to.length - 1), "share") if
      letter.negative? || to.letters.empty? || (runs = runs_in(to)).runs.empty?

    where, how = moved(letter, runs, to)
    Place.new(start_in(to, where, offset, letter, how), how)
  end

  # The range in +other+ of the passage from one offset up to another, or nil
  # when its words are gone. A passage somebody wrote into, and left most of,
  # is still that passage.
  def move_range(from, to_offset, to:)
    return [ from, to_offset ] if to.sha256 == sha256

    first = letter_from(from)
    last = letter_before(to_offset)
    return sign_in(to, from, to_offset) if from >= to_offset || first.nil? || last.nil? || last < first
    return nil if to.letters.empty?

    ends = passage_in(to, first, last)
    ends && [ start_in(to, ends.first, from, first, "near"), stop_in(to, ends.last, to_offset, last) ]
  end

  protected

  def letters = index.letters

  # -- characters of the text, each with its offset in the markup ----------

  def characters = index.text_offsets.bytesize / 4

  # In a form where a character is found without counting those before it.
  def text(first, last)
    @wide ||= index.text.encode(Encoding::UTF_32LE).b
    @wide.byteslice(first * 4, (last - first + 1) * 4).force_encoding(Encoding::UTF_32LE).encode(Encoding::UTF_8)
  end

  def offset_of(character) = Reader::Anchor.offset_at(index.text_offsets, character)
  def letter_offset(letter) = Reader::Anchor.offset_at(index.letter_offsets, letter)

  # The first character, and the first letter, at an offset or after it.
  def character_from(offset) = first_from(index.text_offsets, offset)
  def letter_from(offset) = first_from(index.letter_offsets, offset)

  # The last ones before it.
  def character_before(offset) = last_before(index.text_offsets, offset)
  def letter_before(offset) = last_before(index.letter_offsets, offset)

  private

  # Raises one of UNREADABLE; .find has asked for it before anybody else does.
  def index = @index ||= Reader::Anchor.cached(sha256, @half) { @markup.call }

  def first_from(packed, offset)
    (0...packed.bytesize / 4).bsearch { |position| Reader::Anchor.offset_at(packed, position) >= offset }
  end

  def last_before(packed, offset)
    before = (first_from(packed, offset) || packed.bytesize / 4) - 1
    before unless before.negative?
  end

  # The first and the last character of the words from one offset up to another,
  # or nil when there are none.
  def whole_words(from, to)
    first = character_from(from)
    last = character_before([ to, from + 1 ].max)
    return nil unless first && last && first <= last

    first -= 1 while first.positive? && one_word?(first - 1)
    last += 1 while last < characters - 1 && one_word?(last)
    [ first, last ]
  end

  # Are the character and the next one letters of one word, with no tag
  # between them?
  def one_word?(character)
    pair = text(character, character + 1)
    pair.match?(/\A[\p{L}\p{M}\p{Nd}]{2}\z/) && offset_of(character + 1) - offset_of(character) == pair[0].bytesize
  end

  # -- moving -------------------------------------------------------------

  def runs_in(other)
    @runs[other.sha256] ||= Reader::UnchangedRuns.new(letters, other.letters)
  end

  # [letter in the other text, how] for a letter of this one.
  def moved(letter, runs, other)
    enough = [ SAME, letters.bytesize - letter ].min
    run = runs.from(letter)
    return [ run.map(letter), "same" ] if run && run.old_end - letter >= enough

    expected = expected_at(letter, runs, other)
    again = nearest(other, letters.byteslice(letter, SAME), expected) if enough == SAME
    again ? [ again, "same" ] : [ expected, "near" ]
  end

  # Where the letter would be: at its place in the passage around it that is
  # unchanged, or as far as it was from the one before to the one after.
  def expected_at(letter, runs, other)
    run = runs.from(letter)
    return run.map(letter) if run

    before, after = runs.neighbours(letter)
    at = if before.new_end <= after.new_start
      gone = after.old_start - before.old_end
      before.new_end + (letter - before.old_end) * (after.new_start - before.new_end) / gone
    elsif before.new_start <= after.new_start
      # Nothing stands between the two now, and the end of the one reads like
      # the start of the other.
      other.line_start(after.new_start, before.new_end)
    elsif letter - before.old_end <= after.old_start - letter
      before.new_end
    else
      after.new_start
    end
    at.clamp(0, other.letters.bytesize - 1)
  end

  # Where +passage+ is in the other text, nearest to a letter of it.
  def nearest(other, passage, expected)
    return nil unless other.letters.include?(passage)

    after = other.letters.index(passage, expected)
    before = other.letters.rindex(passage, expected)
    [ before, after ].compact.min_by { |at| (at - expected).abs }
  end

  # The range of a passage without a letter in it (an arrow, three dots), or of
  # a mere point. What comes after it says where it is; it is gone when
  # something else stands there.
  def sign_in(other, from, to_offset)
    place = move_offset(from, to: other)
    return nil unless place.how == "same"
    return [ place.at, place.at ] if from >= to_offset

    stop = [ place.at + to_offset - from, other.length ].min
    [ place.at, stop ] if other.between(place.at, stop) == between(from, to_offset)
  end

  # [first, last] letter in the other text of the passage first..last, or nil.
  def passage_in(other, first, last)
    runs = runs_in(other)
    whole = runs.runs.select { |run| run.cover?(first) && run.cover?(last) }.max_by(&:length)
    return [ whole.map(first), whole.map(last) ] if whole

    count = last - first + 1
    expected = expected_at(first, runs, other)
    at = nearest(other, letters.byteslice(first, count), expected)
    return [ at, at + count - 1 ] if at && (count >= MARK || expected?(other, runs, first, last, at))

    rewritten_in(other, runs, first, last)
  end

  # A short passage found again: is it the one that was marked?
  def expected?(other, runs, first, last, at)
    count = last - first + 1
    passage = letters.byteslice(first, count)
    return true if count >= SHORT_MARK && [ letters, other.letters ].all? { |text| text.index(passage) == text.rindex(passage) }

    before = runs.neighbours(first).first
    after = runs.neighbours(last).last
    at >= before.new_end && at + count <= after.new_start
  end

  # A passage with some of its words changed: half of it is left, and what
  # stands between its ends is not another passage.
  def rewritten_in(other, runs, first, last)
    count = last - first + 1
    return nil if runs.unchanged(first, last) * 2 < count

    from = expected_at(first, runs, other)
    run = runs.upto(last)
    to = run ? run.map(last) : expected_at(last, runs, other)
    [ from, to ] if to > from && (to - from + 1).between?(count / 2, count * 2)
  end

  # The offset in the other version of the letter +where+, which is +letter+
  # here, where +offset+ is the start of the place: with the quotes and the
  # like before the letter when they are the same, else at the start of a word.
  def start_in(other, where, offset, letter, how)
    character = other.character_from(other.letter_offset(where))
    here = character_from(letter_offset(letter))
    first = character_from(offset)
    lead = first && first < here ? text(first, here - 1).lstrip : ""
    size = lead.length
    if size.positive? && character >= size && other.text(character - size, character - 1) == lead
      character -= size
    elsif how == "near"
      character = other.word_start(character)
    end
    other.offset_of(character)
  end

  # The offset a passage ends before in the other version: what stood between
  # its last letter and its end here is taken along when it is the same.
  def stop_in(other, where, offset, letter)
    character = other.character_from(other.letter_offset(where))
    here = character_from(letter_offset(letter))
    last = character_before(offset)
    if last > here && character + last - here < other.characters &&
       other.text(character + 1, character + last - here) == text(here + 1, last)
      character += last - here
    end
    room = character + 1 < other.characters ? other.offset_of(character + 1) - other.offset_of(character) : other.length
    other.offset_of(character) + [ offset - offset_of(last), room ].min.clamp(1, nil)
  end

  protected

  # The last of the letters first..last that begins a line, else the last one.
  def line_start(first, last)
    last = [ last, letters.bytesize - 1 ].min
    last.downto([ first, last - 500 ].max).find { |letter| line_start?(character_from(letter_offset(letter))) } || last
  end

  # Does a tag stand before the character, or before the quote it follows?
  def line_start?(character)
    character -= 1 while character.positive? && text(character - 1, character - 1).match?(/[^\p{L}\p{M}\p{Nd}[:space:]]/)
    character.zero? || offset_of(character) - offset_of(character - 1) > text(character - 1, character - 1).bytesize
  end

  def word_start(character)
    character -= 1 while character.positive? && one_word?(character - 1)
    character
  end
end
