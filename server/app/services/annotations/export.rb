# A scope of highlights and notes as one file, Markdown or CSV: book by book in
# title order, each book's in the order they stand in it.
#
# It is a response body. Only the ids are held for the whole file; the rows are
# read and written BATCH at a time, so the memory does not grow with the texts.
module Annotations
  class Export
    BATCH = 200

    # Kindle rows go by location (or page). A row made in the web reader has
    # neither: it goes by the section of the book its CFI starts with
    # ("epubcfi(/6/14!/..." is step 14 of the spine).
    ORDER = <<~SQL.squish.freeze
      lower(COALESCE(books.title, annotations.raw_title)), annotations.book_id,
      CASE WHEN annotations.book_id IS NULL THEN annotations.raw_title END,
      annotations.location_start IS NULL, annotations.location_start,
      annotations.page IS NULL, annotations.page,
      CASE WHEN annotations.cfi LIKE 'epubcfi(/6/%' THEN CAST(substr(annotations.cfi, 12) AS INTEGER) END,
      annotations.added_at, annotations.id
    SQL
    SPINE_STEP = %r{\Aepubcfi\(/6/(\d+)}

    # What both formats say about one annotation, as plain text. `passage` is
    # the text of the book, `remark` what the reader typed.
    Entry = Data.define(:group, :title, :author, :kind, :passage, :remark, :location, :date, :reader) do
      def self.from(annotation)
        book = annotation.book
        # A note typed on a Kindle is all there is in its row. One made in the
        # web reader holds the passage it was written about as well.
        typed_alone = annotation.kind == "note" && annotation.source != "web"
        passage, remark = typed_alone ? [ nil, annotation.content ] : [ annotation.content, annotation.note ]
        new(group: book ? book.id : annotation.raw_title,
            title: Export.clean(book ? book.title : annotation.raw_title).squish,
            author: Export.clean(book ? book.author : annotation.raw_author).squish,
            kind: annotation.kind, passage: Export.clean(passage), remark: Export.clean(remark),
            location: annotation.location_label || Export.section(annotation.cfi),
            date: annotation.added_at&.to_date, reader: annotation.user&.name)
      end
    end

    # Text that stays text: valid UTF-8, one kind of line break, no other
    # control characters.
    def self.clean(text)
      text.to_s.scrub("").gsub(/\r\n?/, "\n").gsub(/[[:cntrl:]&&[^\n]]/, " ").strip
    end

    # "section 7", the part of the book a CFI points into; nil for no CFI.
    def self.section(cfi)
      step = cfi.to_s[SPINE_STEP, 1]
      step && "section #{step.to_i / 2}"
    end

    # A heading per book, its author, then each highlight as a quotation with
    # the note under it and a line that says where, when and who.
    class Markdown
      # Characters that mean something to Markdown inside a line, and those
      # that do only at its start. Escaped, a text is shown as it was written.
      INLINE = /[\\`*_\[\]<>~]|&(?=#?\w+;)/
      LINE_START = /\A[#+=|-]/
      LIST_NUMBER = /\A(\d{1,9})([.)])(?=\s|\z)/

      def head = +""

      def entry(entry)
        out = +""
        if entry.group != @group
          @group = entry.group
          out << "# #{escape(entry.title)}\n\n"
          out << "*#{escape(entry.author)}*\n\n" if entry.author.present?
        end
        out << lines(entry.passage).gsub(/^/, "> ").gsub(/^> $/, ">") << "\n\n" if entry.passage.present?
        out << lines(entry.remark) << "\n\n" if entry.remark.present?
        facts = [ entry.location, entry.date && I18n.l(entry.date, format: :long), entry.reader ].compact_blank
        out << "— #{facts.map { |fact| escape(fact) }.join(" · ")}\n\n" if facts.any?
        out
      end

      private

      # A line break in the text stays one (two spaces at the end of a line).
      def lines(text)
        text.split("\n").map { |line| escape(line.strip) }.join("\n").gsub(/(?<=[^\n])\n(?=[^\n])/, "  \n")
      end

      def escape(line)
        line.gsub(INLINE) { |char| "\\#{char}" }.sub(LINE_START) { |char| "\\#{char}" }.sub(LIST_NUMBER, '\1\\\\\2')
      end
    end

    # One row per highlight or note under a header. The mark in front says the
    # file is UTF-8: without it a spreadsheet may read "Città" as "CittÃ ".
    class Csv
      BYTE_ORDER_MARK = "\uFEFF".freeze
      HEADERS = [ "Book", "Author", "Kind", "Highlight", "Note", "Location", "Date", "Reader" ].freeze
      # A cell that starts like this is a formula to a spreadsheet, in the
      # full-width forms too.
      FORMULA = /\A[=+\-@＝＋－＠]/

      def head = +"#{BYTE_ORDER_MARK}#{CSV.generate_line(HEADERS)}"

      def entry(entry)
        CSV.generate_line([ entry.title, entry.author, entry.kind, entry.passage, entry.remark, entry.location,
                            entry.date&.iso8601, entry.reader ].map { |value| cell(value) })
      end

      private

      # An apostrophe in front makes it text, and nothing else is changed.
      def cell(value)
        value = value.presence
        value&.match?(FORMULA) ? "'#{value}" : value
      end
    end

    WRITERS = { "md" => Markdown, "csv" => Csv }.freeze

    # format: a key of WRITERS.
    def initialize(scope, format)
      @writer = WRITERS.fetch(format)
      @ids = scope.left_joins(:book).reorder(Arel.sql(ORDER)).pluck("annotations.id")
    end

    def each
      writer = @writer.new
      chunk = writer.head
      @ids.each_slice(BATCH) do |ids|
        annotations(ids).each { |annotation| chunk << writer.entry(Entry.from(annotation)) }
        yield chunk
        chunk = +""
      end
      yield chunk unless chunk.empty?
    end

    private

    # In the order of ids; one deleted since they were read is left out.
    def annotations(ids)
      Annotation.where(id: ids).includes(:book, :user).index_by(&:id).values_at(*ids).compact
    end
  end
end
