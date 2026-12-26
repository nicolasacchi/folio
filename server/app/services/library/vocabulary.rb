# The words looked up on a Kindle, into the notebook of whoever looked them up.
# The Kindle uploads its whole list (Library::VocabularyFile) whenever it grew;
# a lookup is known by its id there and is taken once (KindleLookup).
#
# The list names the book and the time, but no reader. The book is the one of that
# title that was sent to this Kindle. The reader is the one whose bookmark in it
# moved next on that Kindle, within a day. It is nobody's to tell when that was
# more than an hour later and somebody else had the book too that day: a Kindle
# that was offline knows only the last time of each. When the day is over without a
# bookmark, it is the only reader who has one there at all, for a lookup from after
# the first one Folio saw: before that, somebody else may have had the book.
# Everything else waits: a word never goes into a notebook by a guess.
#
# So an upload only stores the lookups (.import). Whose they are is decided after
# it and after every pass of the Kindle (.settle, in SettleKindleLookupsJob),
# when the bookmarks of that pass are in.
class Library::Vocabulary
  NEXT_BOOKMARK_WITHIN = 24.hours
  AT_ONCE = 1.hour
  # Counted from the day Folio heard of the lookup, not from the lookup: the
  # first list of a Kindle goes back for years.
  GIVE_UP_AFTER = 60.days
  # A first upload has thousands, and nobody else can write while some are saved.
  PORTION = 200

  Bookmark = Struct.new(:at, :reader_id)

  def self.import(device, path) = new(device).import(Library::VocabularyFile.read(path))
  def self.settle(device) = new(device).settle

  def initialize(device)
    @device = device
    @readers = Hash.new { |readers, id| readers[id] = User.find(id) }
  end

  # → { new:, waiting: }: the lookups Folio did not know, and all of this
  # Kindle's that have no reader yet, the new ones among them.
  def import(lookups)
    added = add(lookups)
    find_books
    { new: added, waiting: waiting.count }
  end

  # Puts what waits into the notebooks, as far as its reader is known by now, and
  # gives up on what has waited long enough.
  def settle
    find_books
    Book.where(id: waiting.select(:book_id)).find_each { |book| settle_book(book, waiting.where(book: book).to_a) }
    waiting.where(created_at: ...GIVE_UP_AFTER.ago)
      .update_all(outcome: "skipped", passage: nil, updated_at: Time.current)
  end

  private

  def waiting = KindleLookup.waiting.where(device: @device)

  # An id is a place in a book. With a later time than Folio knows, the word was
  # looked up there again, by whoever that was: the row starts anew.
  def add(lookups)
    known = KindleLookup.where(device: @device).pluck(:lookup_key, :looked_up_at).to_h
    fresh = lookups.select { |lookup| known[lookup.lookup_key].nil? || lookup.looked_up_at > known[lookup.lookup_key] }
    now = Time.current
    rows = fresh.map do |lookup|
      supported = Dictionary::SUPPORTED_LANGS.include?(lookup.lang)
      lookup.to_h.merge(
        device_id: @device.id, user_id: nil, book_id: nil, created_at: now, updated_at: now,
        outcome: supported ? "waiting" : "skipped", passage: (lookup.passage if supported)
      )
    end
    rows.each_slice(500) { |slice| KindleLookup.upsert_all(slice, unique_by: %i[device_id lookup_key]) }
    rows.size
  end

  # The books of the lookups that have none, which this Kindle may have got since.
  def find_books
    homeless = waiting.where(book_id: nil).where.not(book_title: nil)
    homeless.distinct.pluck(:book_title, :book_author).each do |title, author|
      book = book_on_kindle(title, author) or next
      homeless.where(book_title: title, book_author: author).update_all(book_id: book.id)
    end
  end

  # nil also when two of them are called that and the author does not tell which.
  # A book that is being sent again counts by the bookmark it left.
  def book_on_kindle(title, author)
    sent = @device.deliveries.where.not(delivered_at: nil).select(:book_id)
    read = ReadingState.where(device: @device).select(:book_id)
    titled = Library::Clippings.titled(title)
    books = titled.where(id: sent).or(titled.where(id: read)).to_a
    if books.many?
      wanted = Library::Clippings.normalize_author(author)
      books.select! { |book| Library::Clippings.author_matches?(book.author, wanted) }
    end
    books.first if books.one?
  end

  def settle_book(book, lookups)
    states = ReadingState.where(book: book, device: @device).to_a
    bookmarks = bookmarks_in(book, states, lookups)
    sole = sole_reader_id(states)
    sampled = ReadingSample.where(book: book, device: @device).minimum(:sampled_at)
    first_seen = [ sampled, *states.map(&:content_mtime) ].compact.min

    lookups.each_slice(PORTION) do |portion|
      KindleLookup.transaction do
        portion.each do |lookup|
          at = lookup.happened_at
          followed = bookmarks_after(bookmarks, at)
          reader_id =
            if followed.any?
              next_reader_id(followed, at)
            elsif at < NEXT_BOOKMARK_WITHIN.ago && first_seen && at >= first_seen
              sole
            end
          keep(lookup, @readers[reader_id]) if reader_id
        end
      end
    end
  end

  # Every bookmark that may answer for one of +lookups+, in order. A reader who
  # turned no page left no sample, only the time of the bookmark.
  def bookmarks_in(book, states, lookups)
    first, last = lookups.map(&:happened_at).minmax
    samples = ReadingSample.where(book: book, device: @device, sampled_at: first..(last + NEXT_BOOKMARK_WITHIN))
    bookmarks = samples.pluck(:sampled_at, :user_id).map { |at, reader_id| Bookmark.new(at, reader_id) }
    bookmarks.concat(states.map { |state| Bookmark.new(state.content_mtime, state.reader&.id) }).sort_by!(&:at)
  end

  def bookmarks_after(bookmarks, at)
    from = bookmarks.bsearch_index { |bookmark| bookmark.at >= at }
    from ? bookmarks.drop(from).take_while { |bookmark| bookmark.at <= at + NEXT_BOOKMARK_WITHIN } : []
  end

  # nil also when the bookmark is nobody's.
  def next_reader_id(bookmarks, at)
    reader_id = bookmarks.first.reader_id
    return if bookmarks.first.at > at + AT_ONCE && bookmarks.any? { |bookmark| bookmark.reader_id != reader_id }

    reader_id
  end

  # nil also when nobody's bookmark is beside a reader's: somebody else reads it.
  def sole_reader_id(states)
    readers = states.map(&:reader).uniq
    readers.first&.id if readers.one?
  end

  def keep(lookup, reader)
    found = Dictionary.lookup(lookup.word, lang: lookup.lang)
    VocabEntry.upsert_lookup(
      user: reader, word: lookup.word, lang: lookup.lang, book_id: lookup.book_id, context: lookup.passage,
      lemma: found ? found[:lemma] : Dictionary.normalize_word(lookup.word).presence || lookup.word,
      gloss: found && found[:entries].first[:glosses].first,
      looked_up_at: lookup.happened_at, keep_gloss: true
    )
    lookup.update!(user: reader, outcome: "kept", passage: nil)
  end
end
