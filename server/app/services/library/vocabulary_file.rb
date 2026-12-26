# Reads the lookups out of a Kindle's vocab.db, the SQLite file where the stock
# reader keeps the words that were looked up:
#
#   WORDS      id ("<lang>:<word>"), word, stem, lang, …
#   LOOKUPS    id, word_key → WORDS.id, book_key → BOOK_INFO.id, usage (the
#              sentence), timestamp (milliseconds), …
#   BOOK_INFO  id, title, authors, …
#
# The file comes from a device, and a SQLite file can carry code of its own
# (views, virtual tables, computed columns), so it is believed in nothing: it is
# opened for reading only, the three names must be plain tables, a statement has
# a time limit, and every value is cut to a length.
module Library::VocabularyFile
  class Invalid < StandardError; end

  Lookup = Struct.new(:lookup_key, :word, :stem, :lang, :book_title, :book_author, :passage, :looked_up_at,
    keyword_init: true)

  # The columns without which a lookup says nothing. The others may be missing.
  REQUIRED = {
    "WORDS" => %w[id word],
    "LOOKUPS" => %w[id word_key book_key timestamp],
    "BOOK_INFO" => %w[id title]
  }.freeze

  # Of a longer list the newest are read: the older ones came with an earlier
  # upload.
  MAX_ROWS = 20_000
  MAX_KEY = 200
  MAX_WORD = 100
  MAX_NAME = 500
  MAX_PASSAGE = 2_000
  # The year 9999, the last one a time column holds.
  MAX_MILLISECONDS = 253_402_300_799_000
  # Nothing else runs in this process while SQLite is at work.
  STATEMENT_TIMEOUT_MS = 2_000

  module_function

  # → array of Lookup, the newest first. Raises Invalid for a file that is not
  # that database.
  def read(path)
    open(path) do |db|
      columns = REQUIRED.to_h { |table, required| [ table, columns_of(db, table, required) ] }
      REQUIRED.each_key do |table|
        raise Invalid, "damaged" unless db.get_first_value("PRAGMA quick_check(#{table})") == "ok"
      end

      db.execute(lookups_sql(columns)).map { |row| lookup(row) }
        .reject { |lookup| lookup.lookup_key.blank? || lookup.word.blank? }.uniq(&:lookup_key)
    end
  rescue SQLite3::Exception => e
    raise Invalid, e.message
  end

  # Of a file that is open for reading only, SQLite leaves out the CHECK
  # expressions, which quick_check would run. immutable: SQLite looks for no journal beside the file and makes none, which
  # also lets it read a file in WAL mode without writing.
  def open(path, &block)
    flags = SQLite3::Constants::Open::READONLY | SQLite3::Constants::Open::URI
    SQLite3::Database.open("file:#{path}?immutable=1", flags: flags) do |db|
      db.statement_timeout = STATEMENT_TIMEOUT_MS
      db.execute("PRAGMA trusted_schema=OFF")
      db.execute("PRAGMA cell_size_check=ON")
      block.call(db)
    end
  end

  # Asks the schema itself, where a virtual table has no page of its own. SQLite's
  # list of tables would work out every view in the file first, which a few nested
  # ones make endless, and no time limit ends that.
  def columns_of(db, table, required)
    plain = db.get_first_value(
      "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND rootpage > 0 AND name = ? COLLATE NOCASE", [ table ]
    )
    raise Invalid, "no table #{table}" unless plain

    columns = db.execute("PRAGMA table_xinfo(#{table})")
    raise Invalid, "computed columns in #{table}" if columns.any? { |column| column.last != 0 }

    names = columns.map { |column| column[1].scrub.downcase }
    missing = required - names
    raise Invalid, "#{table} has no #{missing.join(", ")}" if missing.any?

    names
  end

  def lookups_sql(columns)
    cut = lambda do |table, column, length|
      next "NULL" unless columns.fetch(table).include?(column)

      "substr(CAST(#{table}.#{column} AS TEXT), 1, #{length})"
    end

    <<~SQL
      SELECT #{cut.("LOOKUPS", "id", MAX_KEY)}, #{cut.("LOOKUPS", "word_key", MAX_KEY)},
             CAST(LOOKUPS.timestamp AS INTEGER) AS looked_up_ms, #{cut.("LOOKUPS", "usage", MAX_PASSAGE)},
             #{cut.("WORDS", "word", MAX_WORD)}, #{cut.("WORDS", "stem", MAX_WORD)}, #{cut.("WORDS", "lang", MAX_WORD)},
             #{cut.("BOOK_INFO", "title", MAX_NAME)}, #{cut.("BOOK_INFO", "authors", MAX_NAME)}
      FROM LOOKUPS
      JOIN WORDS ON WORDS.id = LOOKUPS.word_key
      LEFT JOIN BOOK_INFO ON BOOK_INFO.id = LOOKUPS.book_key
      WHERE length(LOOKUPS.id) <= #{MAX_KEY}
        AND length(WORDS.word) <= #{MAX_WORD}
        AND looked_up_ms BETWEEN 1 AND #{MAX_MILLISECONDS}
      ORDER BY looked_up_ms DESC
      LIMIT #{MAX_ROWS}
    SQL
  end

  def lookup(row)
    key, word_key, milliseconds, passage, word, stem, lang, title, authors =
      row.map { |value| value.is_a?(String) ? value.scrub.strip : value }
    lang = lang.presence || word_key[/\A[^:]+(?=:)/]

    Lookup.new(
      lookup_key: key, word: word, stem: stem.presence, lang: lang.to_s.downcase[/\A[a-z]+/],
      book_title: title.presence, book_author: authors.presence, passage: passage.presence,
      # Whole seconds, as the sidecars have them that a lookup is compared with.
      looked_up_at: Time.zone.at(milliseconds / 1000)
    )
  end
end
