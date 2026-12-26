require "rails_helper"

RSpec.describe User, type: :model do
  let!(:user) { create(:user) }

  it "normalizes the email address" do
    user.update!(email_address: "  Nik@Example.COM ")
    expect(user.email_address).to eq("nik@example.com")
  end

  describe "name" do
    it "starts as the email's local part, capitalised, when none is given" do
      expect(user.name).to eq("User")
      expect(create(:user, email_address: "serena.rossi@example.com").name).to eq("Serena.rossi")
      expect(create(:user, email_address: "#{"a" * 40}@example.com").name).to eq("A#{"a" * 23}")
    end

    it "keeps a given name, trimmed" do
      expect(create(:user, email_address: "nik@example.com", name: "  Nicola ").name).to eq("Nicola")
    end

    it "must be present once the user exists" do
      expect(user.update(name: " ")).to be(false)
      expect(user.errors[:name]).to be_present
    end

    it "is at most 24 characters" do
      expect(user.update(name: "N" * 24)).to be(true)
      expect(user.update(name: "N" * 25)).to be(false)
    end

    it "refuses control characters" do
      [ "Ni\u0007cola", "Nico\nla", "Nic\tola", "Nicola\u0000x" ].each do |name|
        expect(user.update(name: name)).to be(false), "accepted #{name.inspect}"
      end
      expect(user.reload.name).to eq("User")
    end

    it "orders readers by name, whatever the case" do
      user.update!(name: "nicola")
      serena = create(:user, email_address: "s@example.com", name: "Serena")
      anna = create(:user, email_address: "z@example.com", name: "Anna")

      expect(described_class.by_name).to eq([ anna, user, serena ])
    end
  end

  describe "deleting a reader who has bookmarks on a Kindle" do
    let(:book) { create(:book) }
    let(:kindle) { create(:device) }
    let(:other) { create(:user, email_address: "serena@example.com") }

    def bookmark(reader, bytes:, on: kindle, of: book)
      ReadingState.new(book: of, device: on, user: reader).store!(bytes, content_mtime: 1.hour.ago)
    end

    it "leaves their bookmark in the household as nobody's, and other readers' untouched" do
      create(:delivery, book: book, device: kindle, owner: user)
      his = bookmark(user, bytes: "his")
      hers = bookmark(other, bytes: "hers")

      user.destroy!

      expect(his.reload.user).to be_nil
      expect(File.binread(his.absolute_path)).to eq("his")
      expect(hers.reload.user).to eq(other)
      expect(File.binread(hers.absolute_path)).to eq("hers")
      expect(book.latest_reading_state(user: nil)).to eq(his)
    end

    it "leaves every bundle where its row says when the deletion fails after their bookmarks were released" do
      nobodys = bookmark(nil, bytes: "nobody's")
      his = bookmark(user, bytes: "his")
      elsewhere = bookmark(user, bytes: "another book", of: create(:book))
      written_back = bookmark(user, bytes: "rewritten", on: Device.web_reader!)
      # The same user, whose deletion fails at its very last step.
      failing = Class.new(User) do
        def self.name = "User"
        after_destroy { raise ActiveRecord::RecordNotDestroyed, "the deletion did not go through" }
      end

      expect { failing.find(user.id).destroy! }.to raise_error(ActiveRecord::RecordNotDestroyed)

      expect(User.where(id: user.id)).to exist
      rows = [ nobodys, his, elsewhere, written_back ].map(&:reload)
      expect(rows.map(&:user)).to eq([ nil, user, user, user ])
      expect(rows.map { |row| File.binread(row.absolute_path) }).to eq([ "nobody's", "his", "another book", "rewritten" ])
    end

    it "drops their bookmark where the book already has nobody's, and what the web reader wrote back for them" do
      nobodys = bookmark(nil, bytes: "nobody's")
      his = bookmark(user, bytes: "his")
      written_back = bookmark(user, bytes: "rewritten", on: Device.web_reader!)
      elsewhere = bookmark(user, bytes: "another book", of: create(:book))
      gone = [ his, written_back ].map(&:absolute_path)

      user.destroy!

      expect(ReadingState.all).to contain_exactly(nobodys, elsewhere)
      expect(elsewhere.reload.user).to be_nil
      expect(File.binread(nobodys.absolute_path)).to eq("nobody's")
      expect(gone.select(&:exist?)).to be_empty
    end
  end

  it "authenticates by password" do
    expect(user.authenticate("password")).to eq(user)
    expect(user.authenticate("wrong")).to be_falsey
  end

  describe "reader_preferences" do
    it "returns defaults when nothing is stored" do
      expect(user.reader_preferences).to eq(User::DEFAULT_READER_PREFERENCES)
    end

    it "deep-merges stored values over defaults" do
      user.update!(reader_preferences: { "fontSize" => 120, "theme" => "dark" })
      prefs = user.reload.reader_preferences
      expect(prefs["fontSize"]).to eq(120)
      expect(prefs["theme"]).to eq("dark")
      expect(prefs["fontFamily"]).to eq("publisher")
      expect(prefs["hyphenate"]).to eq(true)
      expect(prefs["keepScreenOn"]).to eq(true)
    end

    it "whitelists keys, clamps numbers, and ignores junk without raising" do
      result = user.update_reader_preferences!(
        "fontSize" => 999,
        "lineHeight" => 0.5,
        "margin" => -10,
        "theme" => "neon",
        "flow" => "paginated",
        "fontFamily" => "literata",
        "justify" => true,
        "hyphenate" => "false",
        "keepScreenOn" => "0",
        "evil" => "drop me",
        "fontSize_hack" => 1
      )

      expect(result["fontSize"]).to eq(200)
      expect(result["lineHeight"]).to eq(1.2)
      expect(result["margin"]).to eq(0)
      expect(result["theme"]).to eq("light") # invalid theme ignored; default remains
      expect(result["flow"]).to eq("paginated")
      expect(result["fontFamily"]).to eq("literata")
      expect(result["justify"]).to eq(true)
      expect(result["hyphenate"]).to eq(false)
      expect(result["keepScreenOn"]).to eq(false)
      expect(result).not_to have_key("evil")
    end

    it "accepts all eight font family keys" do
      User::FONT_FAMILIES.each do |key|
        prefs = user.update_reader_preferences!("fontFamily" => key)
        expect(prefs["fontFamily"]).to eq(key)
      end
    end
  end

  describe "#preferred_kindle" do
    it "returns the preferred physical device" do
      kindle = create(:device, kind: "kindle")
      user.update!(preferred_device: kindle)
      expect(user.preferred_kindle).to eq(kindle)
    end

    it "returns nil when preferred is missing or not a kindle" do
      expect(user.preferred_kindle).to be_nil
      web = Device.web_reader!
      expect {
        user.update!(preferred_device: web)
      }.to raise_error(ActiveRecord::RecordInvalid)
      expect(user.reload.preferred_kindle).to be_nil
    end
  end

  describe "#default_kindle" do
    def kindle(seen: nil) = create(:device, last_seen_at: seen)

    it "is the chosen one, whatever else is in use" do
      chosen = kindle(seen: 1.year.ago)
      kindle(seen: 1.minute.ago)
      user.update!(preferred_device: chosen)

      expect(user.default_kindle).to eq(chosen)
    end

    it "is the only one seen in the last 30 days when none is chosen" do
      kindle
      kindle(seen: 31.days.ago)
      in_use = kindle(seen: 29.days.ago)

      expect(user.default_kindle).to eq(in_use)
      expect(user.preferred_kindle).to be_nil
    end

    it "is the only one there is when none was seen in that time" do
      expect(user.default_kindle).to be_nil

      Device.web_reader!.update!(last_seen_at: 1.minute.ago)
      only = kindle(seen: 1.year.ago)
      expect(user.default_kindle).to eq(only)

      only.update!(last_seen_at: nil)
      expect(user.default_kindle).to eq(only)
    end

    it "is none when it could be one of several" do
      asleep = Array.new(2) { kindle }
      expect(user.default_kindle).to be_nil

      asleep.each { |device| device.update!(last_seen_at: 1.day.ago) }
      expect(user.default_kindle).to be_nil
    end
  end
end
