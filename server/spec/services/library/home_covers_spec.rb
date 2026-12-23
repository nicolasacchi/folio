require 'rails_helper'

RSpec.describe Library::HomeCovers do
  let(:root) { Pathname.new(Dir.mktmpdir("home-covers-spec")) }

  before { allow(Library).to receive(:base_root).and_return(root) }
  after { FileUtils.rm_rf(root) }

  # A real decodable RGB PNG of the given size (raw scanlines, deflated), so
  # the spec needs no binary fixture and no vips to build its own input.
  def write_cover(book, width: 600, height: 900, white: false)
    pixel = ->(x, y) { white ? [ 255, 255, 255 ].pack("CCC") : [ x % 256, y % 256, (x + y) % 256 ].pack("CCC") }
    raw = Array.new(height) { |y| "\x00".b + Array.new(width) { |x| pixel.call(x, y) }.join }.join
    ihdr = [ width, height, 8, 2, 0, 0, 0 ].pack("NNCCCCC")
    chunk = lambda do |type, data|
      [ data.bytesize ].pack("N") + type + data + [ Zlib.crc32(type + data) ].pack("N")
    end
    png = "\x89PNG\r\n\x1a\n".b
    png << chunk.call("IHDR", ihdr) << chunk.call("IDAT", Zlib::Deflate.deflate(raw)) << chunk.call("IEND", "")

    FileUtils.mkdir_p(File.dirname(Library.cover_path(book)))
    File.binwrite(Library.cover_path(book), png)
  end

  def vips(path)
    Vips::Image.new_from_file(path.to_s)
  end

  it "renders a grayscale baseline JPEG that fits 240x320" do
    book = create(:book)
    write_cover(book)

    file = described_class.ensure(book)

    expect(file).to eq(described_class.path(book))
    data = File.binread(file)
    expect(data.byteslice(0, 3).bytes).to eq([ 0xFF, 0xD8, 0xFF ])
    image = vips(file)
    expect(image.bands).to eq(1)
    expect(image.width).to be <= 240
    expect(image.height).to be <= 320
    expect(image.width == 240 || image.height == 320).to be(true)
    expect(data.bytesize).to be <= described_class::MAX_BYTES
    expect(data.b).to include("\xFF\xC0".b) # baseline SOF0
    expect(data.b).not_to include("\xFF\xC2".b) # no progressive SOF2
  end

  it "renders a large grayscale rendition that fits 480x720, beside the thumbnail" do
    book = create(:book)
    write_cover(book, width: 1000, height: 1500)

    file = described_class.ensure(book, large: true)

    expect(file).to eq(described_class.large_path(book))
    image = vips(file)
    expect(image.bands).to eq(1)
    expect(image.width).to be <= 480
    expect(image.height).to be <= 720
    expect(image.width == 480 || image.height == 720).to be(true)
    expect(File.size(file)).to be <= described_class::MAX_BYTES
    expect(vips(described_class.path(book)).height).to eq(320)
    expect(described_class.summary(book, large: true)[:sha256]).to eq(Digest::SHA256.file(file).hexdigest)
  end

  it "never upscales the large rendition either" do
    book = create(:book)
    write_cover(book, width: 300, height: 450)

    expect([ vips(described_class.ensure(book, large: true)).width, vips(described_class.large_path(book)).height ]).to eq([ 300, 450 ])
  end

  it "treats a blank white cover as no cover and does not try it again" do
    book = create(:book)
    write_cover(book, width: 600, height: 900, white: true)

    expect(described_class.ensure(book)).to be_nil
    expect(described_class.ensure(book, large: true)).to be_nil
    expect(described_class.summary(book)).to be_nil
    expect(described_class.known_failure?(book)).to be(true)
    expect(Dir.children(described_class.root)).to eq([ "#{book.public_id}.failed" ])
  end

  it "keeps a mostly dark or mid-grey cover" do
    book = create(:book)
    write_cover(book)

    expect(described_class.ensure(book)).to be_present
  end

  it "never upscales a small cover" do
    book = create(:book)
    write_cover(book, width: 30, height: 40)

    image = vips(described_class.ensure(book))

    expect([ image.width, image.height ]).to eq([ 30, 40 ])
  end

  it "strips metadata" do
    book = create(:book)
    write_cover(book)

    data = File.binread(described_class.ensure(book))

    expect(data).not_to include("Exif")
  end

  it "is cached on the second call" do
    book = create(:book)
    write_cover(book)
    file = described_class.ensure(book)
    File.utime(1.hour.from_now.to_time, 1.hour.from_now.to_time, file) # newer than the cover: a regeneration would reset it
    stamp = File.mtime(file)

    expect(described_class.cached?(book)).to be(true)
    described_class.ensure(book)

    expect(File.mtime(file)).to eq(stamp)
  end

  it "regenerates when the cover is newer" do
    book = create(:book)
    write_cover(book, width: 30, height: 40)
    file = described_class.ensure(book)
    File.utime(2.days.ago.to_time, 2.days.ago.to_time, file)
    write_cover(book, width: 60, height: 80)

    expect(described_class.cached?(book)).to be(false)
    expect(vips(described_class.ensure(book)).width).to eq(60)
  end

  it "returns nil without a cover" do
    expect(described_class.ensure(create(:book))).to be_nil
    expect(described_class.summary(create(:book))).to be_nil
  end

  it "logs and returns nil when the cover cannot be decoded" do
    book = create(:book)
    FileUtils.mkdir_p(File.dirname(Library.cover_path(book)))
    File.binwrite(Library.cover_path(book), "not an image")

    expect(Rails.logger).to receive(:warn).with(/home cover generation failed/)
    expect(described_class.ensure(book)).to be_nil
    expect(File).not_to exist(described_class.path(book))
  end

  it "treats a result over 262144 bytes as no cover and leaves no file" do
    book = create(:book)
    write_cover(book)
    stub_const("Library::HomeCovers::MAX_BYTES", 10)

    expect(described_class.ensure(book)).to be_nil
    expect(File).not_to exist(described_class.path(book))
    expect(described_class.summary(book)).to be_nil
  end

  it "summarises the exact bytes as sha256 and size" do
    book = create(:book)
    write_cover(book)

    summary = described_class.summary(book)
    file = described_class.path(book)

    expect(summary).to eq(sha256: Digest::SHA256.file(file).hexdigest, size: File.size(file))
  end

  describe "failures and atomicity" do
    def write_garbage(book)
      FileUtils.mkdir_p(File.dirname(Library.cover_path(book)))
      File.binwrite(Library.cover_path(book), "not an image")
    end

    it "leaves a marker and does not run libvips again for the same broken cover" do
      book = create(:book)
      write_garbage(book)
      allow(Rails.logger).to receive(:warn)
      allow(ImageProcessing::Vips).to receive(:source).and_call_original

      expect(described_class.ensure(book)).to be_nil
      expect(described_class.known_failure?(book)).to be(true)
      expect(ImageProcessing::Vips).to have_received(:source).once

      expect(described_class.ensure(book)).to be_nil
      expect(described_class.summary(book)).to be_nil
      expect(ImageProcessing::Vips).to have_received(:source).once
    end

    it "tries again when the cover is replaced, and clears the marker on success" do
      book = create(:book)
      write_garbage(book)
      allow(Rails.logger).to receive(:warn)
      described_class.ensure(book)
      expect(described_class.known_failure?(book)).to be(true)

      write_cover(book, width: 30, height: 40)
      File.utime(1.minute.from_now.to_time, 1.minute.from_now.to_time, Library.cover_path(book))

      expect(described_class.known_failure?(book)).to be(false)
      expect(vips(described_class.ensure(book)).width).to eq(30)
      expect(File).not_to exist(described_class.failure_marker(book))
    end

    it "remembers an oversized result too" do
      book = create(:book)
      write_cover(book)
      stub_const("Library::HomeCovers::MAX_BYTES", 10)

      expect(described_class.ensure(book)).to be_nil
      expect(described_class.known_failure?(book)).to be(true)
    end

    it "writes to a temp name and renames, so the final path is never half-written" do
      book = create(:book)
      write_cover(book)
      renames = []
      allow(File).to receive(:rename).and_wrap_original do |original, from, to|
        # Until the last rename the thumbnail's final path does not exist at all.
        expect(File).not_to exist(described_class.path(book))
        expect(File).to exist(from)
        renames << [ from.to_s, to.to_s ]
        original.call(from, to)
      end

      file = described_class.ensure(book)

      expect(renames.size).to eq(2)
      expect(renames.map(&:first)).to all(end_with(".tmp.jpg"))
      expect(renames.map(&:last)).to eq([ described_class.large_path(book).to_s, file.to_s ])
      expect(File).to exist(file)
      expect(Dir.children(described_class.root)).to contain_exactly("#{book.public_id}.jpg", "#{book.public_id}.l.jpg")
    end
  end
end
