require "rails_helper"

RSpec.describe Reader::WebPlace do
  let(:book) { create(:book) }
  let(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let!(:file) { kindle_text_file(book) }

  def saved(**attributes)
    create(:reader_position, book: book, user: serena, fraction: 0.6, percent: 60.0, context: page_at(120), **attributes)
  end

  describe ".locate!" do
    it "finds the page the website shows in the text of the Kindle's file" do
      place = described_class.locate!(saved)

      expect(place).to have_attributes(kindle_position: offset_of(novel, 120), kindle_length: novel.bytesize,
                                       kindle_exact: true, kindle_sha256: file.sha256)
    end

    it "goes by the percentage, a page early, when the page's text is not in the book" do
      place = described_class.locate!(saved(context: { "exact" => "A sentence only another edition of this book has in it." }))

      expect(place).to have_attributes(kindle_position: (novel.bytesize * 0.6).round - 1500, kindle_exact: false)
    end

    it "never goes before the start of the book" do
      expect(described_class.locate!(saved(context: {}, fraction: 0.001)).kindle_position).to eq(0)
    end

    it "leaves the time of the reading alone when it locates it" do
      read_at = Time.zone.local(2026, 12, 20, 21, 10, 5)
      place = saved(updated_at: read_at)

      described_class.locate!(place)

      expect(ReaderPosition.find(place.id).updated_at).to eq(read_at)
    end

    it "does not pass the page before off as the one saved while it was looking" do
      place = saved(updated_at: 1.minute.ago)
      ReaderPosition.find(place.id).update!(context: page_at(150))

      located = described_class.locate!(place)

      expect(described_class.offer(located, sha256: file.sha256)).to be_nil
      expect(described_class.stale?(located, file.sha256)).to be(true)
    end

    it "remembers that a book without a KF8 text has no place, instead of trying again" do
      only_mobi6 = create(:book)
      old = create(:book_file, book: only_mobi6, format: "mobi", path: "#{SecureRandom.hex(4)}/old.mobi")
      MobiFixture.write_with_text(old.absolute_path, compression: 1, text_length: novel.bytesize, text_records: [ novel.b ])
      old.update!(sha256: Library.sha256(old.absolute_path))

      place = described_class.locate!(create(:reader_position, book: only_mobi6, user: serena, fraction: 0.6, percent: 60.0,
                                                               context: page_at(120)))

      expect(described_class.offer(place, sha256: old.sha256)).to be_nil
      expect(described_class.stale?(place, old.sha256)).to be(false)
    end
  end

  describe ".offer" do
    it "is the place with the percent and the time the website shows" do
      place = described_class.locate!(saved)

      expect(described_class.offer(place, sha256: file.sha256)).to eq(
        position: offset_of(novel, 120), length: novel.bytesize, percent: 60.0, at: place.updated_at.to_i,
        exact: true, sha256: file.sha256
      )
    end

    it "offers a place only for the file this Kindle is told to hold" do
      place = described_class.locate!(saved)

      expect(described_class.offer(place, sha256: "another file")).to be_nil
    end

    it "is nothing once the reader has turned the page since" do
      place = described_class.locate!(saved(updated_at: 1.minute.ago))
      place.update!(context: page_at(121))

      expect(described_class.offer(place, sha256: file.sha256)).to be_nil
    end
  end
end
