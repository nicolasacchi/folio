module KindleCatalog
  # The two kinds of row a list or a front section holds: a book row and a
  # navigation row. `sub` is the one line the server chooses for the context.
  module Rows
    module_function

    # context: which second line fits the page the rows sit on.
    #   :default       author, then series and number (or the year)
    #   :front_series  series and number
    #   :front_new     author
    #   :author        series and number (or the year); the author is the page
    #   :series        author, then the number in the series
    def books(books, device, context: :default)
      return [] if books.empty?

      preload(books)
      deliveries = device.deliveries.active.where(book_id: books.map(&:id)).index_by(&:book_id)
      books.map do |book|
        status = BookStatus.for(book, device, delivery: deliveries[book.id])
        book_row(book, status.list_state, sub_for(book, context))
      end
    end

    def book_row(book, state, sub)
      { t: "book", id: book.public_id, title: Text.clean(book.title, 200), sub: Text.clean(sub, 200),
        state: state, snippet: nil }
    end

    def nav(key, label, meta)
      { t: "nav", k: key, label: Text.clean(label, 120), meta: meta }
    end

    def sub_for(book, context)
      author = book.author.presence
      series = series_label(book)
      year = book.published_year&.to_s
      case context
      when :front_series then series.to_s
      when :front_new then author.to_s
      when :author then (series || year).to_s
      when :series then [ author, series_number(book) ].compact.join(" · ")
      else [ author, series || year ].compact.join(" · ")
      end
    end

    # "The Tidewater Quartet #2", or just the name when it has no number.
    def series_label(book)
      return nil if book.series.blank?

      number = series_number(book)
      number ? "#{book.series} #{number}" : book.series
    end

    def series_number(book)
      index = book.series_index
      return nil unless index

      "##{index == index.to_i ? index.to_i : index}"
    end

    def preload(books)
      ActiveRecord::Associations::Preloader.new(records: books, associations: %i[book_files conversions]).call
    end
  end
end
