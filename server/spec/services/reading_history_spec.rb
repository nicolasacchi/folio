require "rails_helper"

RSpec.describe ReadingHistory do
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
