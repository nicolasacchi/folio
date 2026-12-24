module KindleCatalog
  # One book: what it is, what it is to this device (BookStatus), the size of
  # the file the device would download, the cover's hash, whose it is on this
  # device, and up to three links on. Reads only; a protected book's file is
  # never opened.
  module BookScreen
    module_function

    # audience: who is using the Kindle. Only for a reader does the page say
    # whose the book is (`reader`) and offer to make it theirs
    # (`delivery.can_claim`); for nobody both keys are there and say nothing.
    # size: a PageSize, which says how much of the description is sent.
    def call(device, public_id, audience, size)
      reader = audience.reader
      book = audience.books.includes(:book_files, :conversions).find_by(public_id: public_id)
      raise NotFound unless book

      delivery = device.deliveries.active.includes(:owner).find_by(book_id: book.id)
      status = BookStatus.for(book, device, delivery: delivery)
      Screen.envelope(screen: "book", key: "book:#{book.public_id}", title: book.title, meta: meta(book))
        .merge(id: book.public_id, by: Text.clean(book.display_author, 200), size_bytes: size_bytes(book, delivery),
               blurb: Text.plain(book.description, size.blurb), cover: cover(book),
               delivery: status.to_delivery.merge(can_claim: claimable?(delivery, reader)),
               device: { paused: device.paused?, removals: boolean_or_nil(device.reported_removals) },
               reader: owner(delivery, reader), links: links(book, device, audience))
    end

    # "Make it mine": the book is on its way to or on this Kindle, and is
    # somebody else's or nobody's.
    def claimable?(delivery, reader)
      !reader.nil? && !delivery.nil? && delivery.user_id != reader.id
    end

    # { id:, name: } of the delivery's owner; nil for no delivery or a shared book.
    def owner(delivery, reader)
      owner = reader && delivery&.owner
      owner && { id: ReaderProfiles.id_of(owner), name: Text.clean(owner.name, User::NAME_MAX) }
    end

    # Series and number, then the year; nil when there is neither.
    def meta(book)
      [ Rows.series_label(book), book.published_year&.to_s ].compact.join(" · ").presence
    end

    # The size of the file this device would download; nil while no Kindle
    # file exists.
    def size_bytes(book, delivery)
      book.kindle_file&.delivery_size(variant: delivery&.variant || "auto")
    end

    # Hash and size of exactly what the cover route serves, or nil.
    def cover(book)
      return nil unless book.cover?
      return nil if Library::HomeCovers.known_failure?(book)

      Library::HomeCovers.summary(book)
    end

    def links(book, device, audience)
      list = []
      if book.series.present?
        count = audience.books.where(series: book.series).count
        list << { k: "ser:#{Keys.digest("series", book.series)}", label: "More in this series (#{count})" }
      end
      list << { k: "author:#{Keys.digest("author", book.author)}", label: "More by this author" } if book.author.present?
      if device.catalog_notes?
        notes = Notes.scope(audience, book).count
        list << { k: "notes:#{book.public_id}", label: "Notes (#{notes})" } if notes.positive?
      end
      list.first(3)
    end

    def boolean_or_nil(value)
      [ true, false ].include?(value) ? value : nil
    end
  end
end
