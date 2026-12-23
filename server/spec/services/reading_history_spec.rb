require "rails_helper"

RSpec.describe ReadingHistory do
  include ActiveSupport::Testing::TimeHelpers

  let(:book) { create(:book) }
  let(:device) { create(:device) }
  let(:base) { Time.zone.local(2026, 12, 10, 20, 0, 0) }

  def sample(offset, percent, b: book, d: device)
    ReadingSample.create!(book: b, device: d, sampled_at: base + offset, progress_percent: percent, source: "kindle")
  end

  def history
    described_class.new(ReadingSample.all)
  end

  it "is empty without samples" do
    expect(history).to be_empty
    expect(history.current_streak).to eq(0)
    expect(history.longest_streak).to eq(0)
    expect(history.reading_rate).to be_nil
  end

  it "splits sessions at 30 minute gaps and leaves single-sample durations unknown" do
    sample(0, 10)
    sample(10.minutes, 12)
    sample(29.minutes, 14) # 19 min after the previous: same session
    sample(2.hours, 20)    # alone

    sessions = history.sessions
    expect(sessions.size).to eq(2)
    expect(sessions.first.duration).to eq(29.minutes.to_f)
    expect(sessions.first.sample_count).to eq(3)
    expect(sessions.first.percent_gain).to eq(4.0)
    expect(sessions.last.duration).to be_nil
    expect(history.unknown_duration_sessions).to eq(1)
    expect(history.known_seconds).to eq(29.minutes.to_f)
  end

  it "does not merge samples of different books into one session" do
    sample(0, 10)
    sample(1.minute, 5, b: create(:book))
    expect(history.sessions.size).to eq(2)
  end

  describe "two readers taking turns in one book on one Kindle" do
    let(:nicola) { create(:user, email_address: "nicola@example.com") }
    let(:serena) { create(:user, email_address: "serena@example.com") }

    before do
      # Nicola reads 60 → 62% for ten minutes; Serena takes the Kindle five
      # minutes later and reads 10 → 13% for twenty.
      sample(0, 60).update!(user: nicola)
      sample(10.minutes, 62).update!(user: nicola)
      sample(15.minutes, 10).update!(user: serena)
      sample(35.minutes, 13).update!(user: serena)
    end

    it "does not merge their samples into one session" do
      sessions = history.sessions

      expect(sessions.map { |s| [ s.sample_count, s.duration, s.percent_gain ] })
        .to eq([ [ 2, 10.minutes.to_f, 2.0 ], [ 2, 20.minutes.to_f, 3.0 ] ])
    end

    it "keeps nobody's reading of the book a session of its own" do
      sample(5.minutes, 80)

      expect(history.sessions.map(&:sample_count)).to contain_exactly(2, 2, 1)
    end

    it "counts each reader's minutes for that reader only" do
      travel_to(base + 1.hour) do
        expect(described_class.reader_summary(nicola)).to include(week_minutes: 10)
        expect(described_class.reader_summary(serena)).to include(week_minutes: 20)
      end
    end

    it "says a reader finished the book only when their own bookmark did" do
      sample(40.minutes, 99).update!(user: serena)

      travel_to(base + 1.hour) do
        expect(described_class.reader_summary(serena)).to include(finished_year: 1)
        expect(described_class.reader_summary(nicola)).to include(finished_year: 0)
      end
    end
  end

  it "computes current and longest streaks" do
    today = Time.zone.today
    [ 0, 1, 2, 5, 6 ].each { |ago| ReadingSample.create!(book: book, device: device, sampled_at: (today - ago).in_time_zone + 12.hours, progress_percent: ago, source: "kindle") }
    h = history
    expect(h.current_streak(today)).to eq(3)
    expect(h.longest_streak).to eq(3)
    expect(h.current_streak(today + 3)).to eq(0)
  end

  it "keeps yesterday's streak alive until today is read" do
    today = Time.zone.today
    [ 1, 2 ].each { |ago| ReadingSample.create!(book: book, device: device, sampled_at: (today - ago).in_time_zone + 12.hours, progress_percent: ago, source: "kindle") }
    expect(history.current_streak(today)).to eq(2)
  end

  it "reports started and finished using the shared finished threshold" do
    sample(0, 5)
    sample(1.day, Book::READING_FINISHED_THRESHOLD.to_f) # exactly at threshold: not finished
    sample(2.days, Book::READING_FINISHED_THRESHOLD + 1)
    sample(3.days, 100)

    h = history
    expect(h.started[book.id]).to eq(base)
    expect(h.finished[book.id]).to eq(base + 2.days)
    finished = h.finished_books.sole
    expect(finished.days_to_finish).to eq(2)
  end

  it "only offers a reading rate with enough measurable sessions" do
    3.times do |i|
      sample(i.days, 10)
      sample(i.days + 30.minutes - 1.second, 20) # < 30 min gap? 29m59s: still one session of ~30 min
    end
    rate = history.reading_rate
    expect(rate[:sessions]).to eq(3)
    expect(rate[:percent_per_hour]).to be_within(0.1).of(20.0)
  end

  it "splits per device" do
    sample(0, 1)
    sample(1.hour, 2, d: create(:device))
    expect(history.per_device.map(&:samples)).to eq([ 1, 1 ])
  end

  it "builds day activity from samples" do
    sample(0, 1)
    sample(5.minutes, 2)
    day = history.days[base.to_date]
    expect(day[:samples]).to eq(2)
    expect(day[:sessions]).to eq(1)
    expect(day[:known_seconds]).to eq(300.0)
  end

  it "keeps two devices reading the same book in separate sessions" do
    other = create(:device)
    sample(0, 10)
    sample(3.minutes, 11)
    sample(6.minutes, 80, d: other)
    sample(9.minutes, 81, d: other)

    sessions = history.sessions
    expect(sessions.size).to eq(2)
    expect(sessions.map(&:percent_gain)).to contain_exactly(1.0, 1.0)
    expect(history.per_device.map(&:sessions)).to eq([ 1, 1 ])
  end

  it "does not bridge a device's sessions with another device's samples of the same book" do
    other = create(:device)
    sample(0, 10)
    sample(20.minutes, 50, d: other)
    sample(40.minutes, 11) # 40 minutes after this device's previous sample: a new session

    expect(history.sessions.count { |s| s.device_id == device.id }).to eq(2)
    expect(history.sessions.count { |s| s.device_id == other.id }).to eq(1)
  end

  it "does not let rendering the heatmap change the streaks" do
    ReadingSample.create!(book: book, device: device, sampled_at: 3.days.ago, progress_percent: 5, source: "kindle")
    h = history
    before = [ h.current_streak, h.days.size ]
    helper = Class.new { include ActionView::Helpers; include ReadingHelper; def l(*args, **opts) = I18n.l(*args, **opts) }.new
    helper.reading_heatmap(h.days)

    expect([ h.current_streak, h.days.size ]).to eq(before)
    expect(h.days.fetch(Time.zone.today, nil)).to be_nil
  end

  it "buckets days in the configured zone, not UTC" do
    # 22:30 UTC on 10 July is 00:30 on the 11th in Rome.
    ReadingSample.create!(book: book, device: device, sampled_at: Time.utc(2026, 7, 10, 22, 30), progress_percent: 5, source: "kindle")

    expect(history.days.keys).to eq([ Date.new(2026, 7, 11) ])
  end

  it "calls a book whose first sample is already finished 'on or before', not started" do
    sample(0, 100)
    h = history

    expect(h.started).to be_empty
    finished = h.finished_books.sole
    expect(finished).to be_on_or_before
    expect(finished.days_to_finish).to be_nil
  end

  describe "#summary" do
    it "is the streak, the week's known minutes and the year's finished books" do
      today = Date.new(2026, 12, 10)
      sample(0, 10)                 # 20:00 UTC on the 10th: today in Rome
      sample(20.minutes, 99)        # same sitting, and the book is finished
      sample(-1.day, 5)             # yesterday, a lone sample: no known minutes
      sample(-6.days, 3, b: create(:book))
      sample(-6.days + 10.minutes, 4, b: Book.last)
      sample(-7.days, 2, b: create(:book))
      sample(-7.days + 25.minutes, 3, b: Book.last)

      expect(history.summary(today)).to eq(streak_days: 2, week_minutes: 30, finished_year: 1)
    end

    it "is all zeroes on a day with nothing recent" do
      sample(-40.days, 10)

      expect(history.summary(Date.new(2026, 12, 10))).to eq(streak_days: 0, week_minutes: 0, finished_year: 0)
    end
  end

  describe ".reader_summary" do
    let(:reader) { create(:user) }

    it "is nil for a reader with no samples of their own" do
      sample(0, 10)

      expect(described_class.reader_summary(reader)).to be_nil
    end

    it "counts only the samples that are the reader's" do
      sample(0, 99)
      sample(0, 20, b: create(:book)).update!(user: reader)

      travel_to(base + 1.hour) do
        expect(described_class.reader_summary(reader)).to eq(streak_days: 1, week_minutes: 0, finished_year: 0)
      end
    end
  end

  describe ".cached" do
    let(:memory) { ActiveSupport::Cache::MemoryStore.new }
    let(:reader) { create(:user) }
    let(:other) { create(:user, email_address: "other@example.com") }

    before { allow(Rails).to receive(:cache).and_return(memory) }

    it "is recomputed when a sample changes hands, though no sample was added or removed" do
      shared = sample(0, 10)
      expect(described_class.cached(reader).sample_count).to eq(1)
      expect(described_class.cached(other).sample_count).to eq(1)

      ReadingSample.attribute_unowned!(book_id: book.id, device_id: device.id, user: other)

      expect(shared.reload.user).to eq(other)
      expect(described_class.cached(reader).sample_count).to eq(0)
      expect(described_class.cached(other).sample_count).to eq(1)
    end

    it "is recomputed when nobody's samples become the reader's own: what was two sessions is one" do
      sample(0, 10)
      sample(10.minutes, 12).update!(user: reader)
      expect(described_class.cached(reader).sessions.map(&:sample_count)).to eq([ 1, 1 ])

      ReadingSample.attribute_unowned!(book_id: book.id, device_id: device.id, user: reader)

      history = described_class.cached(reader)
      expect(history.sample_count).to eq(2)
      expect(history.sessions.map { |session| [ session.sample_count, session.duration ] }).to eq([ [ 2, 10.minutes.to_f ] ])
    end
  end

  it "answers the stats with a bounded number of queries however many samples exist" do
    rows = 300.times.map { |i| { book_id: book.id, device_id: device.id, sampled_at: base - i.hours, progress_percent: 1.0, source: "kindle", created_at: Time.current, updated_at: Time.current } }
    ReadingSample.insert_all(rows)
    count = 0
    counter = ->(*, payload) { count += 1 unless payload[:name] == "SCHEMA" }
    ActiveSupport::Notifications.subscribed(counter, "sql.active_record") do
      h = history
      h.load!
    end
    expect(count).to be <= 12
  end
end
