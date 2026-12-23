module KindleCatalog
  # The distinct author and series names of the library with their book
  # counts, and the digests that stand for them in screen keys. Computed from
  # the books table and kept for ten minutes (Rails.cache), like the web's
  # category counts: a new author shows up on the Kindle within that time.
  #
  # A child's are of their own books (Audience#books): few, so counted for
  # every answer and never cached, and a book a parent hides is gone from the
  # next one.
  module Index
    TTL = 10.minutes

    module_function

    # { "Ilse Varga" => 4, ... }
    def authors(audience) = counts(:author, audience)

    # { "The Tidewater Quartet" => 4, ... }
    def series(audience) = counts(:series, audience)

    # A name missing from the digests is looked up again in the database once
    # the cached copy is this old: a book by a new author is linked from its
    # own page at once, and its digest must answer before the cache rolls.
    REFRESH_AFTER = 10.seconds

    # The stored name behind a 16-hex digest, or nil.
    def name_for(kind, digest, audience)
      entry = entry(kind, audience)
      name = entry[:digests][digest.to_s]
      return name if name || entry[:built_at] > REFRESH_AFTER.ago

      rebuild(kind, audience)[:digests][digest.to_s]
    end

    # { "1f4e02f7b6354335" => "Ilse Varga", ... }
    def digests(kind, audience) = entry(kind, audience)[:digests]

    def counts(kind, audience) = entry(kind, audience)[:counts]

    # Counts and digests are one cached value, so they never disagree.
    def entry(kind, audience)
      return build(kind, audience) if audience.child?

      Rails.cache.fetch(cache_key(kind), expires_in: TTL) { build(kind, audience) }
    end

    # Only reached for an entry that came from the cache.
    def rebuild(kind, audience)
      build(kind, audience).tap { |fresh| Rails.cache.write(cache_key(kind), fresh, expires_in: TTL) }
    end

    def build(kind, audience)
      counts = audience.books.where.not(kind.to_sym => [ nil, "" ]).group(kind.to_sym).count.to_h
      { counts: counts, digests: counts.keys.to_h { |name| [ Keys.digest(kind.to_s, name), name ] },
        built_at: Time.current }
    end

    def cache_key(kind) = "kindle_catalog/#{kind}_index"

    # Category => book count, the same hash the web library shelf keeps.
    def category_counts(audience)
      return audience.books.group(:category).count if audience.child?

      Rails.cache.fetch("library_categories", expires_in: TTL) { audience.books.group(:category).count }
    end
  end
end
