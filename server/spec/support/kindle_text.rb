# Books whose Kindle file has a real text, for specs about places in it: a
# novel of numbered paragraphs, so that a page of it is found once, and what
# the web reader saves when that page is on the screen.
module KindleText
  PARAGRAPH = "Paragraph %d began with rain over the harbour and ended, as always, with the same old quarrel.".freeze

  # The markup of the KF8 half.
  def novel(paragraphs = 200)
    "<html><body>#{Array.new(paragraphs) { |n| "<p class=\"calibre1\">#{format(PARAGRAPH, n)}</p>" }.join}</body></html>"
  end

  # Where paragraph +number+ starts in +markup+, in bytes.
  def offset_of(markup, number) = markup.b.index("Paragraph #{number} ")

  # ReaderPosition#context of a page that starts at paragraph +number+.
  def page_at(number)
    { "exact" => format(PARAGRAPH, number), "before" => format(PARAGRAPH, number - 1), "after" => format(PARAGRAPH, number + 1) }
  end

  # An AZW3 of +book+ on disk with these texts (a joint file with +mobi6+).
  def kindle_text_file(book, kf8: novel, mobi6: nil)
    file = create(:book_file, book: book, format: "azw3", path: "#{SecureRandom.hex(4)}/novel.azw3")
    MobiFixture.write_with_halves(file.absolute_path, kf8: kf8, mobi6: mobi6)
    file.update!(size: File.size(file.absolute_path), sha256: Library.sha256(file.absolute_path))
    file
  end
end

RSpec.configure do |config|
  config.include KindleText
end
