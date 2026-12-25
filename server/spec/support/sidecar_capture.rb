require "rubygems/package"

# The Paperwhite 12 annotation captures (spec/fixtures/sidecars/pw12_*.azw3r,
# firmware 5.18.5: two highlights and one note each) and what a sync makes of
# them: a reader's bundle on disk, and the My Clippings.txt entries the same
# Kindle wrote for the same annotations.
module SidecarCapture
  # +name+: "pirandello", "camus_reader1" or "camus_reader2".
  def capture(name) = File.binread(Rails.root.join("spec/fixtures/sidecars/pw12_#{name}.azw3r"))

  # A reading state of +user+ (nil: nobody's) with a bundle on disk whose
  # `.azw3r` member is +azw3r+.
  def synced_state(book:, device:, azw3r:, user: nil)
    bytes = bundle(azw3r)

    path = Library.reading_state_path(book, device, user)
    FileUtils.mkdir_p(path.dirname)
    File.binwrite(path, bytes)
    create(:reading_state, book: book, device: device, user: user,
      path: path.relative_path_from(Library.reading_states_root).to_s,
      size: bytes.bytesize, sha256: Digest::SHA256.hexdigest(bytes))
  end

  # The bundle a Kindle sends of a sidecar with this `.azw3r` member.
  def bundle(azw3r)
    tar = StringIO.new("".b)
    Gem::Package::TarWriter.new(tar) { |writer| writer.add_file_simple("book.sdr/book.azw3r", 0o644, azw3r.bytesize) { |io| io.write(azw3r) } }
    ActiveSupport::Gzip.compress(tar.string)
  end

  # One entry of My Clippings.txt as the Paperwhite 12 writes it. +added_on+
  # is the Kindle's wall clock: "Tuesday, December 22, 2026 2:05:50 PM".
  def clipping(title, kind, location, added_on, text)
    "\u{FEFF}#{title}\r\n- Your #{kind} on Location #{location} | Added on #{added_on}\r\n\r\n#{text}\r\n==========\r\n"
  end

  # The six entries the two Camus captures stand for, in the order they were
  # made: reader 2's three, then reader 1's. Location = position / 150 + 1.
  def camus_clippings(title = "Lo straniero (Albert Camus)")
    day = "Tuesday, December 22, 2026"
    [ [ "Highlight", "43-47", "2:05:50 PM", "Ho pensato che era pur sempre una domenica di meno." ],
      [ "Highlight", "48-51", "2:05:53 PM", "Non avevo più niente da fare." ],
      [ "Note", "51", "2:05:59 PM", "Test note" ],
      [ "Highlight", "8-13", "2:06:38 PM", "Oggi la mamma è morta." ],
      [ "Highlight", "14-17", "2:06:42 PM", "Non è colpa mia." ],
      [ "Note", "16", "2:06:46 PM", "Xx" ] ]
      .map { |kind, location, time, text| clipping(title, kind, location, "#{day} #{time}", text) }.join
  end
end
