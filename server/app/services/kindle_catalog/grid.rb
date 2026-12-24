module KindleCatalog
  # The 27-cell letter grids: authors, series, and all books by title.
  module Grid
    TITLES = {
      "authors" => "Authors", "series" => "Series", "all" => "All books"
    }.freeze

    # The letter of a title, in SQL: a to z from the first character as stored,
    # everything else under 0 (titles are not transliterated).
    TITLE_LETTER_SQL =
      "CASE WHEN lower(substr(title, 1, 1)) BETWEEN 'a' AND 'z' THEN lower(substr(title, 1, 1)) ELSE '0' END".freeze

    module_function

    def call(name, audience)
      raise NotFound unless TITLES.key?(name)

      counts = letter_counts(name, audience)
      cells = (Keys::LETTERS + [ Keys::OTHER ]).map do |letter|
        count = counts.fetch(letter, 0)
        { k: count.positive? ? "#{name}:#{letter}" : nil, label: Keys.letter_label(letter), count: count }
      end
      Screen.envelope(screen: "grid", key: name, title: TITLES.fetch(name), meta: meta(name, counts),
                      up: Screen::FRONT).merge(cells: cells)
    end

    # letter => number of authors, series or books under it.
    def letter_counts(name, audience)
      case name
      when "authors" then names_by_letter(Index.authors(audience)).transform_values(&:size)
      when "series" then names_by_letter(Index.series(audience)).transform_values(&:size)
      else audience.books.group(Arel.sql(TITLE_LETTER_SQL)).count
      end
    end

    # letter => the names under it, from the transliterated first character.
    def names_by_letter(names)
      names.keys.group_by { |name| Keys.letter_for(name) }
    end

    def meta(name, counts)
      total = counts.values.sum
      noun = { "authors" => "author", "series" => "series", "all" => "book" }.fetch(name)
      Text.count_words(total, noun)
    end
  end
end
