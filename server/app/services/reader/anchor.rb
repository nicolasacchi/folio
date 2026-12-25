# Maps between a Kindle position (a byte offset into the uncompressed markup
# of the file on that Kindle, see Library::Mobi) and text a person can see,
# which is what the in-browser reader knows a place by.
#
# Everything works on the file the Kindle is given (BookFile#delivery_path),
# not on the file it was made from: a prepared copy is another container with
# other markup, and the same passage sits at another offset in it.
#
# snippet_at is the Kindle -> web direction (offset -> text the client can
# search for); locate is the reverse (text of a page on the website -> the
# offset Library::Krds writes into a sidecar).
#
# The website usually shows the EPUB, whose text differs from the Kindle's in
# everything that is not a letter: white space between paragraphs, quotes,
# dashes, soft hyphens. So places are looked up by letters and digits alone.
module Reader
  module Anchor
    # Namespaced by environment so the test suite's book_file fixtures
    # (often built with deterministic, non-content-derived sha256s) can
    # never collide with a real entry cached by a running dev/production
    # server sharing the same tmp/ directory.
    CACHE_ROOT = Rails.root.join("tmp", "cache", "reader_anchor", Rails.env)

    EXACT_LENGTH = 120

    # Letters of the page searched for as they are.
    NEEDLE_LENGTH = 80
    # When those are not in the book word for word: the length of the pieces
    # looked up one by one, and how far apart two of them may place the page
    # and still agree.
    WINDOW_LENGTH = 24
    WINDOW_DRIFT = 10

    TAG = /<[^>]*>/m
    # The tags a line of text ends at. The markup need not have white space
    # there, and the words on both sides are two words.
    LINE_END = %r{\A</?(?:p|div|br|h[1-6]|li|dt|dd|blockquote|tr|td|th|pre|section|article|figcaption|hr)\b}i
    ENTITY = /&(?:#(\d{1,7})|#[xX](\h{1,6})|(amp|lt|gt|quot|apos|nbsp));/
    NAMED = { "amp" => "&", "lt" => "<", "gt" => ">", "quot" => "\"", "apos" => "'", "nbsp" => " " }.freeze
    WORD = /[\p{L}\p{M}\p{Nd}]+/
    SPACE = /[[:space:]]+/
    OTHER = /[^<&\p{L}\p{M}\p{Nd}[:space:]]+|[<&]/
    WHITESPACE_RE = /\s/

    # One text, ready to be looked up. +text+ is what a person reads (tags
    # gone, entities decoded, white space collapsed), with the byte offset in
    # the markup of each of its characters in +text_offsets+. +letters+ is
    # its letters and digits only, folded (see .fold) and binary, with the
    # offset of each of its BYTES in +letter_offsets+, so that a search
    # needs no character counting. The space between two paragraphs has the
    # offset of the tag it stands for. Offsets are packed, four bytes each.
    Index = Struct.new(:text, :text_offsets, :letters, :letter_offsets)

    module_function

    # {before:, exact:, after:} stripped-text snippet anchored at the raw
    # byte offset (clamped to EOF; offsets that land inside a tag map to
    # the nearest actual text).
    def snippet_at(book_file, offset, half: nil, radius: 300)
      snippet_in(load_or_build(book_file, half), offset, radius: radius)
    end

    # The same in an index already at hand.
    def snippet_in(index, offset, radius: 300)
      text = index.text
      return { before: "", exact: "", after: "" } if text.empty?

      start = nearest_character(index.text_offsets, offset)
      exact_end = trim_trailing_partial_word(text, [ start + EXACT_LENGTH, text.length ].min)
      exact_end = start if exact_end < start

      before_start = trim_leading_partial_word(text, [ start - radius / 2, 0 ].max)
      after_end = trim_trailing_partial_word(text, [ exact_end + radius / 2, text.length ].min)

      {
        before: text[before_start...start].to_s,
        exact: text[start...exact_end].to_s,
        after: text[exact_end...after_end].to_s
      }
    end

    # Byte offset of the start of the passage `exact` in the file's text, or
    # nil when it is not there or nothing says which of several it is.
    def locate(book_file, exact, before: nil, after: nil, half: nil)
      locate_in(load_or_build(book_file, half), exact, before: before, after: after)
    end

    # The same in an index already at hand. The first NEEDLE_LENGTH letters
    # are searched for as they are, and of several places the one whose
    # surroundings match longest is taken. A passage that differs somewhere
    # is looked up piece by piece.
    def locate_in(index, exact, before: nil, after: nil)
      exact = letters_of(exact)
      return nil if exact.empty?

      before = letters_of(before)
      after = letters_of(after)
      needle = exact[0, NEEDLE_LENGTH].b
      hits = find_all(index.letters, needle)
      at = if hits.empty?
        locate_by_windows(index.letters, before, exact, after)
      elsif hits.one?
        hits.first
      else
        best_hit(index.letters, needle, hits, before.b, (exact + after).b.byteslice(needle.bytesize..))
      end
      at && offset_at(index.letter_offsets, at)
    end

    # -- disk cache, content-addressed by the delivered file's sha256 ------

    def load_or_build(book_file, half)
      # Never reads a DRM-protected file's text: no snippet, no anchor.
      return build("") if book_file.drm_protected?

      sha256 = book_file.delivery_sha256
      path = book_file.delivery_path
      entry = cache_path(sha256, half)
      read_cache(entry) || build(Library::Mobi.raw_text(path, half: half)).tap do |index|
        # A file is replaced a moment before its row says so. The entry of the
        # old one must not get the text of the new one, and stay.
        write_cache(entry, index) if Library.sha256(path) == sha256
      end
    end

    # The index of the text of the file +sha256+; the block gives the markup
    # of that very file when there is no entry for it yet.
    def cached(sha256, half)
      path = cache_path(sha256, half)
      read_cache(path) || build(yield).tap { |index| write_cache(path, index) }
    end

    # The number is the shape of the entry; an entry of another shape has
    # another name and is never read.
    def cache_path(sha256, half = nil)
      CACHE_ROOT.join("#{sha256}-#{half || "opened"}-3.bin")
    end

    # The file is the byte lengths of the index's four parts, four bytes each,
    # and then the parts. nil when there is none, or not a whole one.
    def read_cache(path)
      File.open(path, "rb") do |io|
        lengths = io.read(16).to_s.unpack("N4").compact
        next unless lengths.size == 4 && io.size == 16 + lengths.sum

        text, *others = lengths.map { |length| io.read(length) }
        Index.new(text.force_encoding(Encoding::UTF_8), *others)
      end
    rescue SystemCallError
      nil
    end

    def write_cache(path, index)
      FileUtils.mkdir_p(path.dirname)
      tmp = Pathname.new("#{path}.tmp-#{SecureRandom.hex(8)}")
      parts = index.to_a.map(&:b)
      File.binwrite(tmp, parts.map(&:bytesize).pack("N4") + parts.join)
      File.rename(tmp, path)
    rescue SystemCallError
      nil # best-effort — a failed cache write shouldn't break anchoring
    end

    # Removes the entries made a month ago or longer.
    def forget_unused
      CACHE_ROOT.glob("*").each { |path| path.delete if path.mtime < 1.month.ago }
    rescue SystemCallError => error
      Rails.logger.warn("reader anchor: #{error.message}")
    end

    # -- building the index -----------------------------------------------

    # Walks the markup once, token by token, noting where each character and
    # each letter came from.
    def build(raw)
      # Bytes that are not UTF-8 become as many spaces: every offset after
      # them stays true.
      markup = raw.dup.force_encoding(Encoding::UTF_8).scrub { |bytes| " " * bytes.bytesize }
      scanner = StringScanner.new(markup)
      text = +""
      text_offsets = []
      letters = +"".b
      letter_offsets = []
      folded = Hash.new { |folds, cluster| folds[cluster] = fold(cluster).b }

      until scanner.eos?
        at = scanner.pos
        if scanner.skip(TAG)
          if scanner.matched.match?(LINE_END) && !text.empty? && !text.end_with?(" ")
            text << " "
            text_offsets << at
          end
          next
        end

        if scanner.skip(ENTITY)
          run = decode_entity(scanner)
          next unless run

          step = 0 # all of it sits where the entity starts
        else
          run = scanner.scan(WORD) || scanner.scan(SPACE) || scanner.scan(OTHER)
          step = 1 # bytes in the markup for each byte of the run
        end

        if run.match?(SPACE)
          next if text.end_with?(" ")

          text << " "
          text_offsets << at
          next
        end

        text << run
        if run.ascii_only? && step == 1
          offsets = (at...at + run.bytesize).to_a
          text_offsets.concat(offsets)
          next unless run.match?(WORD)

          letters << run.downcase
          letter_offsets.concat(offsets)
        else
          word = run.match?(WORD)
          run.each_grapheme_cluster do |cluster|
            if word
              letters << folded[cluster]
              letter_offsets.concat([ at ] * folded[cluster].bytesize)
            end
            cluster.each_char do |char|
              text_offsets << at
              at += char.bytesize * step
            end
          end
        end
      end

      Index.new(text, text_offsets.pack("N*"), letters, letter_offsets.pack("N*"))
    end

    # The character an entity stands for; nil for a number that is none.
    def decode_entity(scanner)
      return NAMED[scanner[3]] if scanner[3]

      char = [ scanner[1] ? scanner[1].to_i : scanner[2].hex ].pack("U")
      char if char.valid_encoding?
    rescue RangeError
      nil
    end

    # Letters and digits as they are compared: one form for characters that
    # can be written in several (ligatures, combining accents), no case.
    def fold(string)
      string.ascii_only? ? string.downcase : string.unicode_normalize(:nfkc).downcase
    end

    # The folded letters and digits of a plain text, cluster by cluster as
    # .build folds them.
    def letters_of(text)
      text.to_s.scrub("").scan(WORD).flat_map(&:grapheme_clusters).map { |cluster| fold(cluster) }.join
    end

    # -- offsets ------------------------------------------------------------

    def offset_at(packed, position)
      packed.unpack1("N", offset: position * 4)
    end

    # The character of the text nearest to a byte offset in the markup: the
    # last one past the end, and the closer neighbour inside a removed tag.
    def nearest_character(packed, raw_offset)
      count = packed.bytesize / 4
      after = (0...count).bsearch { |position| offset_at(packed, position) >= raw_offset }
      return count - 1 unless after
      return after if after.zero?

      raw_offset - offset_at(packed, after - 1) <= offset_at(packed, after) - raw_offset ? after - 1 : after
    end

    # -- word-boundary trimming --------------------------------------------

    def mid_word?(text, index)
      index.positive? && index < text.length && !text[index - 1].match?(WHITESPACE_RE) && !text[index].match?(WHITESPACE_RE)
    end

    def trim_leading_partial_word(text, from)
      return from unless mid_word?(text, from)

      from += 1 while from < text.length && !text[from - 1].match?(WHITESPACE_RE)
      from
    end

    def trim_trailing_partial_word(text, to)
      return to unless mid_word?(text, to)

      to -= 1 while to.positive? && !text[to - 1].match?(WHITESPACE_RE)
      to
    end

    # -- searching the letters (all strings binary, all positions bytes) ----

    def find_all(letters, needle)
      hits = []
      from = 0
      while (at = letters.index(needle, from))
        hits << at
        from = at + 1
      end
      hits
    end

    # The hit with the longest run of the same letters around it, +before+ it
    # and +following+ the needle; nil when two do equally well.
    def best_hit(letters, needle, hits, before, following)
      best, second = hits.map { |at|
        [ common_suffix(letters, at, before) + common_prefix(letters, at + needle.bytesize, following), at ]
      }.max(2)
      best.last unless best.first == second.first
    end

    # How many bytes ending at +stop+ are those +other+ ends with.
    def common_suffix(letters, stop, other)
      count = 0
      limit = [ stop, other.bytesize ].min
      count += 1 while count < limit && letters.getbyte(stop - count - 1) == other.getbyte(-count - 1)
      count
    end

    # How many bytes from +start+ are those +other+ starts with.
    def common_prefix(letters, start, other)
      count = 0
      count += 1 while count < other.bytesize && letters.getbyte(start + count) == other.getbyte(count)
      count
    end

    # Where the page starts according to pieces of it and of its
    # surroundings that occur once in the book: the estimate of the piece
    # nearest to the start that a second piece agrees with, else nil.
    def locate_by_windows(letters, before, exact, after)
      passage = before + exact + after
      estimates = (0..passage.length - WINDOW_LENGTH).step(WINDOW_LENGTH).filter_map do |first|
        window = passage[first, WINDOW_LENGTH].b
        hit = letters.index(window)
        next if hit.nil? || letters.index(window, hit + 1)

        from_start = passage[0, first].bytesize - before.bytesize
        [ from_start.abs, hit - from_start ]
      end

      _, start = estimates.sort.find do |_, estimate|
        estimates.count { |_, other| (other - estimate).abs <= WINDOW_DRIFT } > 1
      end
      start&.clamp(0, letters.bytesize - 1)
    end
  end
end
