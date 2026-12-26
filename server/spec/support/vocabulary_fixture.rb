# Builds the bytes of a Kindle's vocab.db, with the tables the stock reader makes.
module VocabularyFixture
  SCHEMA = <<~SQL.freeze
    CREATE TABLE WORDS (id TEXT PRIMARY KEY NOT NULL, word TEXT, stem TEXT, lang TEXT, category INTEGER DEFAULT 0, timestamp INTEGER DEFAULT 0, profileid TEXT);
    CREATE TABLE LOOKUPS (id TEXT PRIMARY KEY NOT NULL, word_key TEXT, book_key TEXT, dict_key TEXT, pos TEXT, usage TEXT, timestamp INTEGER DEFAULT 0);
    CREATE TABLE BOOK_INFO (id TEXT PRIMARY KEY NOT NULL, asin TEXT, guid TEXT, lang TEXT, title TEXT, authors TEXT);
  SQL

  module_function

  # lookups: hashes of word:, at:, title: and optionally position:, id:, stem:,
  # lang:, authors:, usage:. A word has one place in a book unless +position+
  # says another.
  def build(*lookups)
    database(SCHEMA) do |db|
      lookups.each do |lookup|
        lang = lookup.fetch(:lang, "en")
        word_key = "#{lang}:#{lookup[:word]}"
        db.execute("INSERT OR IGNORE INTO WORDS (id, word, stem, lang) VALUES (?, ?, ?, ?)",
          [ word_key, lookup[:word], lookup[:stem], lang ])
        db.execute("INSERT OR IGNORE INTO BOOK_INFO (id, title, authors) VALUES (?, ?, ?)",
          [ "B:#{lookup[:title]}", lookup[:title], lookup[:authors] ])
        db.execute("INSERT INTO LOOKUPS (id, word_key, book_key, usage, timestamp) VALUES (?, ?, ?, ?, ?)",
          [ lookup[:id] || place(lookup), word_key, "B:#{lookup[:title]}", lookup[:usage],
            (lookup[:at].to_f * 1000).to_i ])
      end
    end
  end

  # A lookup's id as the Kindle makes it: the book, the position and the length of
  # the word there. The time is not in it.
  def place(lookup)
    book = Digest::SHA256.hexdigest(lookup[:title]).upcase.first(28)
    position = lookup[:position] || Zlib.crc32(lookup[:word])
    "CR!#{book}:AV0IAAD0AAAA:#{position}:#{lookup[:word].length}"
  end

  # The bytes of a database made by +sql+ and the block.
  def database(sql)
    Dir.mktmpdir do |dir|
      path = File.join(dir, "vocab.db")
      SQLite3::Database.open(path) do |db|
        db.execute_batch(sql)
        db.transaction { yield db } if block_given?
      end
      File.binread(path)
    end
  end
end
