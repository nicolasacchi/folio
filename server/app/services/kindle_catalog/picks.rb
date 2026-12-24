module KindleCatalog
  # "For <Name>": books like the ones a reader read recently, found with the
  # embedding index (Library::Embeddings.nearest).
  #
  # A nearest-neighbour call can take longer than the Kindle waits (a cold one
  # took 21 s in production; the Kindle gives a catalog call 8 s), so nothing
  # is ever computed while answering a request. A request reads what
  # RefreshReaderPicksJob left in Rails.cache, and asks for a refresh when
  # that is missing, older than MAX_AGE, or was made from other seeds. With no
  # index, or nothing cached yet, a reader simply has no picks.
  #
  # A child's picks come from their own catalog (Audience#books). They are
  # filtered by it again when they are read, so a book a parent hides is gone
  # from the next answer; that change also makes the cached picks stale.
  module Picks
    LIMIT = 24
    # The books a reader read last, whose neighbours are the picks.
    SEEDS = 5
    # Asked of the index per seed: far more than LIMIT, because a library
    # holds many editions of one title and only one of them is kept.
    NEIGHBOURS = 80
    MAX_AGE = 12.hours
    KEEP = 30.days
    # A refresh that was asked for is not asked for again within this time,
    # however many requests find the picks stale (or the job failing).
    PENDING = 10.minutes

    module_function

    def title(reader) = "For #{reader.name}"

    # The picks of the audience's reader as books, best first, without those
    # `device` already holds. Reads the cache; never computes.
    def books(audience, device)
      ids = cached_ids(audience.reader)
      return [] if ids.empty?

      ids -= device.deliveries.delivered.where(book_id: ids).pluck(:book_id)
      found = audience.books.where(id: ids).index_by(&:id)
      ids.filter_map { |id| found[id] }
    end

    def cached_ids(reader)
      entry = Rails.cache.read(cache_key(reader))
      refresh_later(reader) if stale?(entry, reader)
      entry ? entry[:book_ids] : []
    end

    def stale?(entry, reader)
      entry.nil? || entry[:built_at] < MAX_AGE.ago || entry[:catalog] != catalog_version(reader) ||
        entry[:seeds] != seed_ids(reader).sort
    end

    # Moves when a parent changes a child's catalog (which touches the child);
    # nil for everybody else, whose catalog is the whole library.
    def catalog_version(reader)
      reader.updated_at.iso8601(6) if reader.child?
    end

    # Queues one refresh. The counter moves in one atomic increment, so
    # requests in flight together queue a single job; with no working cache
    # there is nowhere to keep picks, and nothing is queued.
    def refresh_later(reader)
      count = Rails.cache.increment(pending_key(reader), 1, expires_in: PENDING)
      RefreshReaderPicksJob.perform_later(reader.id) if count == 1
    end

    # The job's body: computes the picks and stores them with the seeds and
    # the catalog they came from. A failure leaves the pending mark in place,
    # so the next try waits for it to run out.
    def refresh!(reader)
      seeds = seed_ids(reader)
      entry = { book_ids: compute(Audience.new(reader), seeds), seeds: seeds.sort, catalog: catalog_version(reader),
                built_at: Time.current }
      Rails.cache.write(cache_key(reader), entry, expires_in: KEEP)
      Rails.cache.delete(pending_key(reader))
      entry
    end

    # The books the reader read most recently, newest first: on a Kindle and
    # in the web reader. Their reading on a Kindle is the sidecar states that
    # are theirs, in whoever's book, plus nobody's state of a book that is
    # theirs on that device (ReadingState#reader); another reader's bookmark
    # in their book is not their reading.
    def seed_ids(reader)
      kindle = ReadingState
        .joins("LEFT OUTER JOIN deliveries ON deliveries.book_id = reading_states.book_id " \
               "AND deliveries.device_id = reading_states.device_id")
        .where("COALESCE(reading_states.user_id, deliveries.user_id) = ?", reader.id).group("reading_states.book_id")
        .order(Arel.sql("MAX(reading_states.content_mtime) DESC")).limit(SEEDS).maximum(:content_mtime)
      web = ReaderPosition.where(user_id: reader.id).group(:book_id)
        .order(Arel.sql("MAX(reader_positions.updated_at) DESC")).limit(SEEDS).maximum(:updated_at)
      kindle.merge(web) { |_book_id, on_kindle, on_web| [ on_kindle, on_web ].max }
        .sort_by { |book_id, at| [ at, book_id ] }.reverse.first(SEEDS).map(&:first)
    end

    # Each seed's nearest books, taken in turn (the first of every seed, then
    # the second, ...), so one long series does not crowd out the rest. Left
    # out: what the reader already had on a Kindle (their own books and the
    # ones they have a bookmark in) or opened in the web reader, external
    # entries and books DRM keeps from a Kindle. A title is picked once (the
    # best-ranked edition stays), and never when the reader already had a
    # book of that title: another edition is not a new book.
    #
    # A child's neighbours are looked for among their books only: the nearest
    # of the whole library would hardly ever be one of them.
    def compute(audience, seeds)
      return [] if seeds.empty? || !Library::Embeddings.available?

      reader = audience.reader
      among = audience.books.pluck(:id) if audience.child?
      known = seeds + Delivery.where(user_id: reader.id).pluck(:book_id) +
              ReadingState.where(user_id: reader.id).pluck(:book_id) +
              ReaderPosition.where(user_id: reader.id).pluck(:book_id)
      books = audience.books.where(id: seeds).index_by(&:id)
      lists = seeds.filter_map { |id| books[id] }.map do |book|
        Library::Embeddings.nearest(book: book, limit: NEIGHBOURS, among: among).map(&:first) - known
      end
      ranked = (0...lists.map(&:size).max.to_i).flat_map { |rank| lists.filter_map { |list| list[rank] } }.uniq
      found = audience.books.where(id: ranked).includes(:book_files).index_by(&:id)
      titles = audience.books.where(id: known).pluck(:title).to_set { |title| title_key(title) }
      ranked.select do |id|
        book = found[id]
        book && Front.sendable?(book) && titles.add?(title_key(book.title))
      end.first(LIMIT)
    end

    # What makes two books the same title: case, runs of whitespace and the
    # punctuation around it do not ("  The Heart. " and "the heart").
    def title_key(title)
      title.to_s.downcase.gsub(/\A[[:punct:][:space:]]+|[[:punct:][:space:]]+\z/, "").squish
    end

    def cache_key(reader) = "kindle_catalog/picks/#{reader.id}"

    def pending_key(reader) = "kindle_catalog/picks_pending/#{reader.id}"
  end
end
