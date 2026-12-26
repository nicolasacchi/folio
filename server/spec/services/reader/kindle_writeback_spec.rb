require "rails_helper"

RSpec.describe Reader::KindleWriteback do
  # Real device captures — see app/services/library/krds.rb's header
  # comment for the byte layout. mbs carries rewritable lpr/fpr
  # positions; mbp1 only has sync_lpr (boolean-only, not rewritable).
  let(:mbs) { File.binread(Rails.root.join("spec/fixtures/sidecars/krds.mbs")) }
  let(:mbp1) { File.binread(Rails.root.join("spec/fixtures/sidecars/krds.mbp1")) }
  let(:book) { create(:book) }
  let(:kindle) { create(:device, kind: "kindle", reader_writeback: true) }

  # tar.gz's the given { member_name => bytes } into a real bundle at
  # kindle's reading_state path and creates the matching ReadingState row.
  def sync_bundle(members, content_mtime: 1.hour.ago, user: nil)
    tar_io = StringIO.new
    Gem::Package::TarWriter.new(tar_io) do |tar|
      members.each { |name, bytes| tar.add_file_simple(name, 0o644, bytes.bytesize) { |io| io.write(bytes) } }
    end
    gz_io = StringIO.new
    gz = Zlib::GzipWriter.new(gz_io)
    gz.write(tar_io.string)
    gz.close
    bytes = gz_io.string

    path = Library.reading_state_path(book, kindle, user)
    FileUtils.mkdir_p(path.dirname)
    File.binwrite(path, bytes)

    create(:reading_state, book: book, device: kindle, user: user,
      path: path.relative_path_from(Library.reading_states_root).to_s,
      content_mtime: content_mtime, size: bytes.bytesize, sha256: Digest::SHA256.hexdigest(bytes))
  end

  describe ".latest_physical_state" do
    let!(:other) { create(:device, kind: "kindle", name: "other-kindle") }
    let!(:user) { create(:user) }

    it "prefers the acting user's preferred device when it has a state" do
      create(:reading_state, book: book, device: other, content_mtime: 1.hour.ago, progress_percent: 10)
      preferred_state = create(:reading_state, book: book, device: kindle, content_mtime: 1.day.ago, progress_percent: 40)
      user.update!(preferred_device: kindle)

      expect(described_class.latest_physical_state(book, user: user)).to eq(preferred_state)
    end

    it "prefers the only Kindle in use for a user who chose none" do
      create(:reading_state, book: book, device: other, content_mtime: 1.hour.ago)
      in_use = create(:reading_state, book: book, device: kindle, content_mtime: 1.day.ago)
      kindle.update!(last_seen_at: 1.hour.ago)

      expect(described_class.latest_physical_state(book, user: user)).to eq(in_use)
    end

    it "falls back to newest content_mtime without a preferred match" do
      older = create(:reading_state, book: book, device: kindle, content_mtime: 2.days.ago, progress_percent: 10)
      newer = create(:reading_state, book: book, device: other, content_mtime: 1.hour.ago, progress_percent: 20)

      expect(described_class.latest_physical_state(book, user: user)).to eq(newer)
      expect(described_class.latest_physical_state(book)).to eq(newer)
      expect(described_class.latest_physical_state(book, user: user)).not_to eq(older)
    end

    describe "with several readers' states for the book" do
      let!(:serena) { create(:user, email_address: "serena@example.com") }

      it "is the user's own, however much newer another reader's or nobody's is" do
        own = create(:reading_state, book: book, device: other, user: user, content_mtime: 3.days.ago)
        create(:reading_state, book: book, device: kindle, user: serena, content_mtime: 1.minute.ago)
        create(:reading_state, book: book, device: kindle, content_mtime: 2.minutes.ago)

        expect(described_class.latest_physical_state(book, user: user)).to eq(own)
      end

      it "is their own on their preferred Kindle before their newer one elsewhere" do
        user.update!(preferred_device: kindle)
        preferred_state = create(:reading_state, book: book, device: kindle, user: user, content_mtime: 3.days.ago)
        create(:reading_state, book: book, device: other, user: user, content_mtime: 1.hour.ago)

        expect(described_class.latest_physical_state(book, user: user)).to eq(preferred_state)
      end

      it "is their own elsewhere before nobody's on their preferred Kindle" do
        user.update!(preferred_device: kindle)
        create(:reading_state, book: book, device: kindle, content_mtime: 1.hour.ago)
        own = create(:reading_state, book: book, device: other, user: user, content_mtime: 3.days.ago)

        expect(described_class.latest_physical_state(book, user: user)).to eq(own)
      end

      it "is nobody's when they have none, and nothing when only another reader has one" do
        create(:reading_state, book: book, device: kindle, user: serena, content_mtime: 1.minute.ago)
        expect(described_class.latest_physical_state(book, user: user)).to be_nil

        nobodys = create(:reading_state, book: book, device: other, content_mtime: 1.day.ago)
        expect(described_class.latest_physical_state(book, user: user)).to eq(nobodys)
      end

      it "is never a write-back, their own included" do
        create(:reading_state, book: book, device: Device.web_reader!, user: user, content_mtime: 1.minute.ago)

        expect(described_class.latest_physical_state(book, user: user)).to be_nil
      end
    end
  end

  describe "write-back per reader" do
    let!(:nicola) { create(:user, email_address: "nicola@example.com") }
    let!(:serena) { create(:user, email_address: "serena@example.com") }

    def web_states = book.reading_states.where(device: Device.web_reader!)

    def members_of(state)
      members = {}
      Zlib::GzipReader.open(state.absolute_path.to_s) do |gz|
        Gem::Package::TarReader.new(gz) { |tar| tar.each { |e| members[e.full_name] = e.read.to_s.b if e.file? } }
      end
      members
    end

    def position_in(state)
      Library::Krds.parse(members_of(state).fetch("Book.sdr/Book.mbs")).objects.find { |o| o.name == "fpr" }.children[0].value
    end

    it "writes nothing when only another reader has a bundle for the book" do
      hers = sync_bundle({ "Book.sdr/Book.mbs" => mbs }, user: serena)
      before = File.binread(hers.absolute_path)

      result = described_class.call(book: book, offset: 4242, user: nicola)

      expect(result).to have_attributes(written: false, reason: :no_reading_state)
      expect(web_states).to be_empty
      expect(File.binread(hers.absolute_path)).to eq(before)
    end

    it "stores the copy as the user's own state under the web device, made from their own bundle" do
      sync_bundle({ "Book.sdr/Book.mbs" => mbs, "Book.sdr/whose.txt" => "nicola's".b }, user: nicola, content_mtime: 2.days.ago)
      sync_bundle({ "Book.sdr/Book.mbs" => mbs, "Book.sdr/whose.txt" => "serena's".b }, user: serena)

      expect(described_class.call(book: book, offset: 4242, user: nicola).written).to be(true)

      written = web_states.sole
      expect(written.user).to eq(nicola)
      expect(position_in(written)).to eq("4242")
      expect(members_of(written)["Book.sdr/whose.txt"]).to eq("nicola's")
    end

    it "keeps two readers' write-backs of one book apart" do
      sync_bundle({ "Book.sdr/Book.mbs" => mbs }, user: nicola)
      sync_bundle({ "Book.sdr/Book.mbs" => mbs }, user: serena)

      described_class.call(book: book, offset: 1111, user: nicola)
      described_class.call(book: book, offset: 2222, user: serena)
      described_class.call(book: book, offset: 3333, user: nicola)

      his, hers = web_states.where(user: nicola).sole, web_states.where(user: serena).sole
      expect([ position_in(his), position_in(hers) ]).to eq(%w[3333 2222])
    end

    it "continues nobody's bundle for a reader with none, as the one shared write-back of the book" do
      nobodys = sync_bundle({ "Book.sdr/Book.mbs" => mbs })
      before = File.binread(nobodys.absolute_path)

      expect(described_class.call(book: book, offset: 4242, user: nicola).written).to be(true)
      expect(described_class.call(book: book, offset: 5151, user: serena).written).to be(true)

      expect(web_states.sole.user).to be_nil
      expect(position_in(web_states.sole)).to eq("5151")
      expect(File.binread(nobodys.absolute_path)).to eq(before)
      expect(nobodys.reload.user).to be_nil
    end

    # What the device API then offers: the manifest's reading_state and the
    # bundle GET serves, for a Kindle that opted in to write-back.
    describe "who is offered the result", type: :request do
      let(:shared_kindle) { create(:device, kind: "kindle", reader_writeback: true, name: "shared-kindle") }

      before do
        create(:book_file, :on_disk, book: book, format: "azw3")
        allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false)
        allow(Library::HomeCovers).to receive(:ensure).and_return(nil)
      end

      def announced(device)
        get "/api/v1/manifest", headers: { "X-Api-Token" => device.raw_token }
        response.parsed_body["items"].sole["reading_state"]
      end

      def served(device, reader: nil)
        headers = { "X-Api-Token" => device.raw_token }
        headers["X-Reader-Id"] = reader.id.to_s if reader
        get "/api/v1/books/#{book.public_id}/reading_state", headers: headers
        response
      end

      it "is the shared book's Kindle for a write-back that continues nobody's bundle, whoever wrote it" do
        create(:delivery, :delivered, book: book, device: kindle)
        on_kindle = sync_bundle({ "Book.sdr/Book.mbs" => mbs })

        described_class.call(book: book, offset: 4242, user: nicola)

        written = web_states.sole
        expect(announced(kindle)).to include("sha256" => written.sha256, "device_id" => Device.web_reader!.id,
                                             "mtime" => written.content_mtime.to_i)
        expect(served(kindle).body.b).to eq(File.binread(written.absolute_path))
        expect(written.sha256).not_to eq(on_kindle.sha256)
        expect(served(kindle, reader: nicola)).to have_http_status(:not_found)
      end

      it "is the user's own book for a write-back that continues their own bundle, and no shared copy" do
        create(:delivery, :delivered, book: book, device: kindle, owner: nicola)
        create(:delivery, :delivered, book: book, device: shared_kindle)
        sync_bundle({ "Book.sdr/Book.mbs" => mbs }, user: nicola)

        described_class.call(book: book, offset: 4242, user: nicola)

        written = web_states.sole
        expect(written.user).to eq(nicola)
        expect(announced(kindle)).to include("sha256" => written.sha256)
        expect(served(kindle).body.b).to eq(File.binread(written.absolute_path))
        expect(served(kindle, reader: nicola).headers["X-Sdr-Sha256"]).to eq(written.sha256)
        expect(announced(shared_kindle)).to be_nil
        expect(served(shared_kindle)).to have_http_status(:not_found)
        expect(served(kindle, reader: serena)).to have_http_status(:not_found)
      end

      it "is nobody on a Kindle that did not opt in" do
        kindle.update!(reader_writeback: false)
        shared_kindle
        create(:delivery, :delivered, book: book, device: kindle)
        on_kindle = sync_bundle({ "Book.sdr/Book.mbs" => mbs })

        described_class.call(book: book, offset: 4242, user: nicola)

        expect(web_states.count).to eq(1)
        expect(announced(kindle)).to include("sha256" => on_kindle.sha256)
        expect(served(kindle).headers["X-Sdr-Sha256"]).to eq(on_kindle.sha256)
      end
    end
  end

  describe "the reader_writeback flag" do
    it "short-circuits when no physical device has opted in" do
      kindle.update!(reader_writeback: false)
      sync_bundle({ "Book.sdr/Book.mbs" => mbs })

      result = described_class.call(book: book, offset: 12_345)

      expect(result.written).to be false
      expect(result.reason).to eq(:writeback_disabled)
    end

    it "short-circuits when the opted-in device isn't physical (a web-kind row doesn't count)" do
      kindle.update!(reader_writeback: false)
      create(:device, kind: "web", reader_writeback: true, name: "not-actually-physical")
      sync_bundle({ "Book.sdr/Book.mbs" => mbs })

      result = described_class.call(book: book, offset: 12_345)

      expect(result.written).to be false
      expect(result.reason).to eq(:writeback_disabled)
    end
  end

  describe "no physical reading state to derive a bundle from" do
    it "returns :no_reading_state when the book has never synced from a physical device" do
      kindle # ensure the opted-in device exists

      result = described_class.call(book: book, offset: 12_345)

      expect(result.written).to be false
      expect(result.reason).to eq(:no_reading_state)
    end
  end

  describe "staleness" do
    it "returns :stale when the basis is older than the latest physical state" do
      sync_bundle({ "Book.sdr/Book.mbs" => mbs }, content_mtime: Time.current)
      basis = build_stubbed(:reading_state, content_mtime: 1.day.ago)

      result = described_class.call(book: book, offset: 12_345, basis_state: basis)

      expect(result.written).to be false
      expect(result.reason).to eq(:stale)
      expect(book.reading_states.find_by(device: Device.web_reader!)).to be_nil # nothing was written
    end

    it "proceeds when the basis matches the latest state's mtime" do
      mtime = Time.zone.at(1_700_000_000)
      sync_bundle({ "Book.sdr/Book.mbs" => mbs }, content_mtime: mtime)
      basis = build_stubbed(:reading_state, content_mtime: mtime)

      result = described_class.call(book: book, offset: 12_345, basis_state: basis)

      expect(result.written).to be true
    end
  end

  describe "member size cap" do
    it "rejects the whole write-back when a bundle member exceeds MAX_MEMBER_BYTES" do
      oversized = "x".b * (described_class::MAX_MEMBER_BYTES + 1)
      sync_bundle({ "Book.sdr/Book.mbs" => mbs, "Book.sdr/huge.bin" => oversized })

      result = described_class.call(book: book, offset: 12_345)

      expect(result.written).to be false
      expect(result.reason).to eq(:oversized_member)
      expect(book.reading_states.find_by(device: Device.web_reader!)).to be_nil # nothing was written
    end
  end

  describe "no rewritable position objects" do
    it "returns :no_position_objects when the only KRDS member has no rewritable position" do
      sync_bundle({ "Book.sdr/Book.mbp1" => mbp1 })

      result = described_class.call(book: book, offset: 12_345)

      expect(result.written).to be false
      expect(result.reason).to eq(:no_position_objects)
    end
  end

  describe "a successful write-back" do
    it "rewrites the position, preserves other members byte-identically, and syncs a new web ReadingState" do
      other_member = "cover thumbnail bytes, not KRDS".b
      sync_bundle({ "Book.sdr/Book.mbs" => mbs, "Book.sdr/Book.mbp1" => mbp1, "Book.sdr/thumb.jpg" => other_member })

      result = described_class.call(book: book, offset: 99_999)
      expect(result.written).to be true
      expect(result.reason).to be_nil

      web_state = book.reading_states.find_by(device: Device.web_reader!)
      expect(web_state).to be_present
      expect(web_state.content_mtime).to be > kindle.reading_states.find_by(book: book).content_mtime

      members = {}
      Zlib::GzipReader.open(web_state.absolute_path.to_s) do |gz|
        Gem::Package::TarReader.new(gz) { |tar| tar.each { |e| members[e.full_name] = e.read.to_s.b if e.file? } }
      end

      expect(members.keys).to eq(%w[Book.sdr/Book.mbs Book.sdr/Book.mbp1 Book.sdr/thumb.jpg])
      expect(members["Book.sdr/thumb.jpg"]).to eq(other_member)
      expect(members["Book.sdr/Book.mbp1"]).to eq(mbp1) # KRDS but no rewritable position -> untouched

      rewritten_mbs = Library::Krds.parse(members["Book.sdr/Book.mbs"])
      expect(rewritten_mbs.objects.find { |o| o.name == "fpr" }.children[0].value).to eq("99999")

      expect(web_state.sha256).to eq(Digest::SHA256.hexdigest(File.binread(web_state.absolute_path)))
      expect(web_state.size).to eq(File.size(web_state.absolute_path))
    end

    it "enqueues ParseSidecarJob for the new web ReadingState row" do
      sync_bundle({ "Book.sdr/Book.mbs" => mbs })

      expect {
        described_class.call(book: book, offset: 42)
      }.to have_enqueued_job(ParseSidecarJob)
    end

    it "clamps the new content_mtime past the latest state's when the clock hasn't moved forward" do
      future_mtime = 1.year.from_now
      sync_bundle({ "Book.sdr/Book.mbs" => mbs }, content_mtime: future_mtime)

      result = described_class.call(book: book, offset: 42)

      expect(result.written).to be true
      web_state = book.reading_states.find_by(device: Device.web_reader!)
      expect(web_state.content_mtime).to be > future_mtime
    end
  end
end
