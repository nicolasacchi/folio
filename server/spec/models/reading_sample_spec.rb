require "rails_helper"

RSpec.describe ReadingSample do
  let(:book) { create(:book) }
  let(:device) { create(:device) }

  def record(at:, percent: 10.0, position: 1000, **extra)
    described_class.record(book: book, device: device, reported_at: at, progress_percent: percent,
      last_position: position, source: "kindle", **extra)
  end

  it "appends a sample, then ignores a repeat of the same position and percent" do
    expect(record(at: 2.hours.ago)).to be_a(described_class)
    expect(record(at: 1.hour.ago)).to be_nil
    expect(described_class.count).to eq(1)
  end

  it "records again once the position or percent changes" do
    record(at: 2.hours.ago)
    expect(record(at: 1.hour.ago, position: 1500, percent: 12.0)).to be_present
    expect(record(at: 30.minutes.ago, position: 1500, percent: 12.04)).to be_nil
    expect(described_class.count).to eq(2)
  end

  it "records nothing when there is neither position nor percent" do
    expect(record(at: 1.hour.ago, percent: nil, position: nil)).to be_nil
  end

  it "clamps a future device clock to the server's receive time" do
    sample = record(at: 3.days.from_now, received_at: 5.minutes.ago)

    expect(sample.sampled_at).to be_within(2.seconds).of(5.minutes.ago)
    expect(sample.content_mtime).to be > 1.day.from_now
  end

  it "keeps separate series per device" do
    record(at: 1.hour.ago)
    other = create(:device)
    expect(described_class.record(book: book, device: other, reported_at: 1.hour.ago,
      progress_percent: 10.0, last_position: 1000, source: "kindle")).to be_present
  end

  it "updates the previous web sample in place when a move follows it too closely" do
    args = { book: book, device: device, source: "web", last_position: nil, min_interval: 30 }
    first = described_class.record(**args, reported_at: 10.seconds.ago, progress_percent: 95.9)
    again = described_class.record(**args, reported_at: Time.current, progress_percent: 100.0)

    expect(again).to eq(first)
    expect(described_class.count).to eq(1)
    expect(first.reload.progress_percent).to eq(100.0)
  end

  it "compares against the sample recorded last, so a slow clock cannot multiply identical re-uploads" do
    record(at: 1.hour.ago, percent: 10.0, position: 1000)
    record(at: 2.days.ago, percent: 20.0, position: 2000)
    5.times { |i| record(at: 2.days.ago + (i + 1).minutes, percent: 20.0, position: 2000) }

    expect(described_class.count).to eq(2)
    times = described_class.order(:id).pluck(:sampled_at)
    expect(times.last).to be >= times.first
  end

  it "decides on the position alone when both samples have one" do
    record(at: 2.hours.ago, percent: nil, position: 5000)
    expect(record(at: 1.hour.ago, percent: 12.5, position: 5000)).to be_nil
    expect(described_class.count).to eq(1)
  end

  describe ".visible_to" do
    it "shows nobody's Kindle samples to everybody but web samples only to their user, even once the user is gone" do
      owner = create(:user)
      other = create(:user, email_address: "other@example.com")
      web = Device.web_reader!
      kindle = described_class.create!(book: book, device: device, sampled_at: 1.day.ago, progress_percent: 1, source: "kindle")
      mine = described_class.create!(book: book, device: web, user: owner, sampled_at: 1.day.ago, progress_percent: 2, source: "web")

      expect(described_class.visible_to(owner)).to contain_exactly(kindle, mine)
      expect(described_class.visible_to(other)).to contain_exactly(kindle)

      orphan = described_class.create!(book: book, device: web, user: nil, sampled_at: 1.day.ago, progress_percent: 3, source: "web")
      expect(described_class.visible_to(other)).not_to include(orphan)

      owner.destroy!
      expect(described_class.visible_to(other)).to contain_exactly(kindle)
      expect(described_class.where(id: mine.id)).not_to exist
    end

    it "counts a reader's own Kindle samples and nobody's, never another reader's" do
      nicola = create(:user, email_address: "nicola@example.com")
      serena = create(:user, email_address: "serena@example.com")
      shared = described_class.create!(book: book, device: device, sampled_at: 3.days.ago, progress_percent: 1, source: "kindle")
      his = described_class.create!(book: book, device: device, user: nicola, sampled_at: 2.days.ago, progress_percent: 2, source: "kindle")
      hers = described_class.create!(book: book, device: device, user: serena, sampled_at: 1.day.ago, progress_percent: 3, source: "kindle")

      expect(described_class.visible_to(nicola)).to contain_exactly(shared, his)
      expect(described_class.visible_to(serena)).to contain_exactly(shared, hers)
      expect(described_class.visible_to(nil)).to contain_exactly(shared, his, hers)
    end
  end

  describe "who a Kindle sample belongs to" do
    let(:nicola) { create(:user, email_address: "nicola@example.com") }
    let(:serena) { create(:user, email_address: "serena@example.com") }

    # What a parsed upload leaves: the one row of +user+ (nil: nobody's) for
    # the book on the device, at this position.
    def state(percent:, position:, at: 1.hour.ago, user: nil)
      row = ReadingState.find_or_initialize_by(book: book, device: device, user: user)
      row.update!(path: "x/#{device.id}-#{user&.id}.tar.gz", content_mtime: at, size: 1, sha256: "s",
                  progress_percent: percent, last_position: position)
      row
    end

    it "is the owner of the book on that device when the sample is recorded" do
      create(:delivery, book: book, device: device, owner: serena)

      sample = described_class.record_from_state(state(percent: 10.0, position: 1000))

      expect(sample).to have_attributes(user: serena, source: "kindle")
    end

    it "is nobody for a shared book, and for a book with no delivery" do
      create(:delivery, book: book, device: device)
      other = create(:book)

      expect(described_class.record_from_state(state(percent: 10.0, position: 1000)).user).to be_nil
      lone = create(:reading_state, book: other, device: device, progress_percent: 5.0, last_position: 50)
      expect(described_class.record_from_state(lone).user).to be_nil
    end

    it "follows the owner of the same book on that device only" do
      elsewhere = create(:device)
      create(:delivery, book: book, device: elsewhere, owner: serena)
      create(:delivery, book: book, device: device, owner: nicola)

      expect(described_class.record_from_state(state(percent: 10.0, position: 1000)).user).to eq(nicola)
    end

    it "is the state's reader, whoever owns the book" do
      create(:delivery, book: book, device: device, owner: nicola)

      sample = described_class.record_from_state(state(percent: 10.0, position: 1000, user: serena))

      expect(sample).to have_attributes(user: serena, source: "kindle")
    end

    it "never records an unchanged position again because a shared book was given to a reader" do
      delivery = create(:delivery, book: book, device: device)
      first = described_class.record_from_state(state(percent: 10.0, position: 1000, at: 3.hours.ago))
      expect(first.user).to be_nil

      delivery.give_to!(serena)
      again = state(percent: 10.0, position: 1000, at: 2.hours.ago, user: serena)

      expect(described_class.record_from_state(again)).to be_nil
      expect(described_class.sole).to have_attributes(id: first.id, user: serena)
      expect(ReadingState.sole).to eq(again)
    end

    it "keeps one series per reader when two take turns in a book on one Kindle" do
      create(:delivery, book: book, device: device, owner: nicola)
      described_class.record_from_state(state(percent: 60.0, position: 6000, at: 6.hours.ago, user: nicola))
      described_class.record_from_state(state(percent: 10.0, position: 1000, at: 5.hours.ago, user: serena))

      # The Kindle changes hands and each sidecar is pushed again as it was:
      # neither is new reading, however far apart the two bookmarks are.
      expect(described_class.record_from_state(state(percent: 60.0, position: 6000, at: 4.hours.ago, user: nicola))).to be_nil
      expect(described_class.record_from_state(state(percent: 10.0, position: 1000, at: 3.hours.ago, user: serena))).to be_nil

      moved = described_class.record_from_state(state(percent: 12.0, position: 1200, at: 2.hours.ago, user: serena))
      expect(moved.user).to eq(serena)
      expect(described_class.order(:id).pluck(:user_id, :last_position))
        .to eq([ [ nicola.id, 6000 ], [ serena.id, 1000 ], [ serena.id, 1200 ] ])
    end

    it "keeps a reader's samples in order of their own series, not of the other reader's clock" do
      create(:delivery, book: book, device: device)
      described_class.record_from_state(state(percent: 60.0, position: 6000, at: 1.hour.ago, user: nicola))

      hers = described_class.record_from_state(state(percent: 10.0, position: 1000, at: 5.hours.ago, user: serena))

      expect(hers.sampled_at).to be_within(1.second).of(5.hours.ago)
    end

    it "keeps a web series per user under the one web device" do
      web = Device.web_reader!
      args = { book: book, device: web, source: "web", last_position: nil, reported_at: Time.current, progress_percent: 40.0 }

      expect(described_class.record(**args, user: nicola)).to be_present
      expect(described_class.record(**args, user: serena)).to be_present
      expect(described_class.record(**args, user: serena)).to be_nil
    end
  end

  describe ".attribute_unowned!" do
    it "gives a reader the samples nobody had for that book on that device, and nothing else" do
      reader = create(:user)
      someone = create(:user, email_address: "someone@example.com")
      other_device = create(:device)
      web = Device.web_reader!
      make = ->(**attrs) { described_class.create!({ book: book, device: device, sampled_at: 1.day.ago, progress_percent: 1, source: "kindle" }.merge(attrs)) }
      unowned = make.()
      theirs = make.(user: someone)
      elsewhere = make.(device: other_device)
      other_book = make.(book: create(:book))
      orphan_web = make.(device: web, source: "web")

      described_class.attribute_unowned!(book_id: book.id, device_id: device.id, user: reader)

      expect(unowned.reload.user).to eq(reader)
      expect(theirs.reload.user).to eq(someone)
      expect([ elsewhere, other_book, orphan_web ].map { |row| row.reload.user_id }).to all(be_nil)
    end
  end

  describe "thinning" do
    before { stub_const("ReadingSample::MAX_PER_SERIES", 10) }

    def seed(time, percent)
      described_class.create!(book: book, device: device, sampled_at: time, progress_percent: percent, source: "kindle")
    end

    it "keeps first and last per day beyond 90 days and never the series' first sample, even when over the cap" do
      day = 200.days.ago.beginning_of_day
      seed(day + 1.hour, 1)
      4.times { |i| seed(day + (2 + i).hours, 2 + i) }
      seed(day + 8.hours, 9)
      recent = 5.times.map { |i| seed(i.hours.ago, 20 + i) }

      described_class.thin!(book.id, device.id)

      kept = described_class.where(book: book, device: device).order(:sampled_at).pluck(:progress_percent)
      expect(kept.first(2)).to eq([ 1.0, 9.0 ])
      expect(kept.size).to eq(2 + recent.size)
    end

    it "drops the oldest non-first samples when still over the cap" do
      15.times { |i| seed((15 - i).days.ago, i) }

      described_class.thin!(book.id, device.id)

      kept = described_class.where(book: book, device: device).order(:sampled_at).pluck(:progress_percent)
      expect(kept.size).to eq(10)
      expect(kept.first).to eq(0.0)
      expect(kept.last).to eq(14.0)
    end

    it "thins one reader's series and leaves another reader's in the same book alone" do
      nicola = create(:user, email_address: "nicola@example.com")
      serena = create(:user, email_address: "serena@example.com")
      15.times { |i| seed((15 - i).days.ago, i).update!(user: nicola) }
      hers = 9.times.map { |i| seed((9 - i).days.ago + 1.hour, 50 + i).tap { |row| row.update!(user: serena) } }

      described_class.thin!(book.id, device.id, nicola.id)

      expect(described_class.where(user: nicola).count).to eq(10)
      expect(described_class.where(user: serena)).to match_array(hers)
    end

    it "never deletes the first sample above the finished threshold, however much is read afterwards" do
      stub_const("ReadingSample::MAX_PER_SERIES", 50)
      stub_const("ReadingSample::THIN_TARGET", 40)
      day = 30.days.ago.beginning_of_day
      30.times { |i| seed(day + i.minutes, i * 3.5) }
      crossing = described_class.where(book: book).where("progress_percent > ?", Book::READING_FINISHED_THRESHOLD).order(:sampled_at).first
      60.times { |i| seed(day + 1.day + i.minutes, 10 + i) } # a re-read

      described_class.thin!(book.id, device.id)

      expect(described_class.where(id: crossing.id)).to exist
      expect(described_class.where(book: book, device: device).count).to be <= 50
    end

    it "keeps at least one sample on every active day when over the cap" do
      stub_const("ReadingSample::MAX_PER_SERIES", 60)
      stub_const("ReadingSample::THIN_TARGET", 48)
      start = 20.days.ago.beginning_of_day + 8.hours
      days = 20.times.map { |d| start + d.days }
      days.each { |t| 12.times { |i| seed(t + (i * 5).minutes, 1) } }
      expect(described_class.where(book: book).count).to eq(240)

      described_class.thin!(book.id, device.id)

      remaining = described_class.where(book: book, device: device)
      expect(remaining.count).to be <= 60
      expect(remaining.pluck(:sampled_at).map { |t| described_class.local_date(t) }.uniq.size).to eq(20)
    end
  end
end
