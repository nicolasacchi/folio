require "csv"

# Bulk-creates file-less catalog entries (Book#external_entry?) from CSV text.
#
# Columns (header row required; any order; every column but title optional):
#   title, author, store, url, purchased_on, drm_free
# A few common spellings are accepted for each header (see HEADER_ALIASES),
# the separator may be a comma, semicolon or tab, and purchased_on may be
# YYYY-MM-DD or DD/MM/YYYY (also with - or .). drm_free is yes/no (also
# true/false, 1/0, si).
#
# Idempotent on normalized title+author+store: a row already in the catalog
# is counted as skipped, never duplicated or overwritten. A bad row is
# reported (with its row number, the header being row 1) and never blocks
# the others. No network access of any kind.
class Library::ExternalCsvImport
  MAX_BYTES = 1.megabyte
  MAX_ROWS = 2000

  Result = Struct.new(:created, :skipped, :rejected, :error, keyword_init: true)

  HEADER_ALIASES = {
    "title" => %w[title titolo name],
    "author" => %w[author authors autore],
    "store" => %w[store source shop retailer negozio],
    "url" => %w[url link external_url],
    "purchased_on" => %w[purchased_on purchase_date purchased date data_acquisto],
    "drm_free" => %w[drm_free drmfree drm_free_available]
  }.freeze
  HEADER_LOOKUP = HEADER_ALIASES.flat_map { |column, names| names.map { |name| [ name, column ] } }.to_h.freeze

  TRUE_VALUES = %w[1 true yes y si sì x].freeze
  FALSE_VALUES = %w[0 false no n].freeze

  def self.call(text)
    new(text).call
  end

  # Text as UTF-8 without ever dropping bytes: UTF-16 (BOM) and, when the
  # bytes are not valid UTF-8, Windows-1252 (what Excel on Windows saves) are
  # transcoded. Bytes with no mapping become U+FFFD, which stays visible.
  def self.decode(raw)
    bytes = raw.b
    if bytes.start_with?("\xFF\xFE".b)
      return bytes.byteslice(2..).force_encoding("UTF-16LE").encode("UTF-8", invalid: :replace, undef: :replace)
    elsif bytes.start_with?("\xFE\xFF".b)
      return bytes.byteslice(2..).force_encoding("UTF-16BE").encode("UTF-8", invalid: :replace, undef: :replace)
    end

    utf8 = bytes.dup.force_encoding(Encoding::UTF_8)
    return utf8 if utf8.valid_encoding?

    bytes.force_encoding(Encoding::Windows_1252).encode(Encoding::UTF_8, invalid: :replace, undef: :replace, replace: "\uFFFD")
  end

  def initialize(text)
    @text = self.class.decode(text.to_s)
  end

  def call
    return failure("Paste a CSV or choose a file.") if @text.strip.empty?
    return failure("That is too large (limit #{MAX_BYTES / 1.megabyte} MB).") if @text.bytesize > MAX_BYTES

    rows = parse
    return rows if rows.is_a?(Result)

    import(rows)
  end

  private

  def failure(message)
    Result.new(created: 0, skipped: 0, rejected: [], error: message)
  end

  def parse
    text = @text.delete_prefix("\uFEFF")
    first_line = text.lines.find { |line| line.strip.present? }.to_s
    separator = [ ",", ";", "\t" ].max_by { |sep| first_line.count(sep) }
    table = CSV.parse(text, headers: true, col_sep: separator, skip_blanks: true, liberal_parsing: true)

    mapping = table.headers.each_with_object({}) do |header, map|
      column = HEADER_LOOKUP[header.to_s.strip.downcase.tr(" -", "__")]
      map[header] = column if column && !map.value?(column)
    end
    unless mapping.value?("title")
      return failure("No title column found. The first row must be a header containing at least “title”.")
    end
    return failure("Too many rows (limit #{MAX_ROWS}).") if table.size > MAX_ROWS

    table.each_with_index.map do |row, index|
      values = mapping.each_with_object({}) { |(header, column), hash| hash[column] = row[header].to_s.strip }
      [ index + 2, values ]
    end
  rescue CSV::MalformedCSVError => error
    failure("The CSV could not be read: #{error.message}")
  end

  def import(rows)
    keys = Book.external_keys
    created = []
    skipped = 0
    rejected = []

    rows.each do |number, values|
      reject = ->(reason) { rejected << { row: number, title: values["title"], reason: reason } }
      next reject.call("title is missing") if values["title"].blank?

      drm_free = parse_drm_free(values["drm_free"])
      next reject.call("drm_free must be yes or no (got “#{values["drm_free"]}”)") if drm_free.nil?

      purchased_on = parse_date(values["purchased_on"])
      next reject.call("purchased_on must be YYYY-MM-DD or DD/MM/YYYY (got “#{values["purchased_on"]}”)") if purchased_on == :invalid

      book = Book.new(
        title: values["title"], author: values["author"], store: values["store"],
        external_url: values["url"], purchased_on: purchased_on, drm_free_available: drm_free,
        external_entry: true, skip_external_duplicate_check: true
      )
      book.valid? # also normalizes the fields the key below is made from
      key = Book.external_key(book.title, book.author, book.store)
      if keys.include?(key)
        skipped += 1
        next
      end
      next reject.call(book.errors.full_messages.to_sentence) unless book.errors.empty?

      if book.save
        keys << key
        created << book
      else
        reject.call(book.errors.full_messages.to_sentence)
      end
    end

    created.each do |book|
      IndexBookJob.perform_later(book.id)
      EmbedBookJob.perform_later(book.id) if Library::Embeddings.available?
    end
    Result.new(created: created.size, skipped: skipped, rejected: rejected)
  end

  # true / false, or nil for something that is neither (blank means false).
  def parse_drm_free(value)
    normalized = value.to_s.strip.downcase
    return false if normalized.empty? || FALSE_VALUES.include?(normalized)

    TRUE_VALUES.include?(normalized) ? true : nil
  end

  # a Date, nil for blank, :invalid otherwise.
  def parse_date(value)
    text = value.to_s.strip
    return nil if text.empty?

    if (match = text.match(/\A(\d{1,2})[\/.\-](\d{1,2})[\/.\-](\d{4})\z/))
      Date.new(match[3].to_i, match[2].to_i, match[1].to_i)
    else
      Date.iso8601(text)
    end
  rescue Date::Error
    :invalid
  end
end
