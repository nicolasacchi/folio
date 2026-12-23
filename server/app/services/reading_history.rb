# Statistics derived from ReadingSample rows.
#
# Cheap parts run in SQL over the whole table (per-day counts, first sample
# and first finish per book, per-device totals); the session-level work
# (which needs each row) is done in Ruby over a bounded recent WINDOW only.
# Results can be cached by the caller (see .cached): the object holds no
# relation once #load! has run.
#
# Everything here is an ESTIMATE built from "position changed" events, not a
# stopwatch:
# - a session is a run of samples of one reader in one book on one device
#   (a series, see ReadingSample.record) less than SESSION_GAP apart, so two
#   readers taking turns in a book are never one long session; its duration
#   is the span between its first and last sample, so a session with a
#   single sample has an UNKNOWN duration (nil), never zero;
# - minutes per day only count sessions whose duration is known;
# - "finished" reuses Book::READING_FINISHED_THRESHOLD (strictly above it),
#   the same rule the shelves use; "time to finish" is the calendar span from
#   the first recorded sample, not time spent reading. A book whose very
#   first sample is already above the threshold (e.g. a backfilled state) is
#   "finished on or before" that date: its start is unknown and it is not
#   counted as started;
# - days are local days in ReadingSample.zone.
class ReadingHistory
  SESSION_GAP = 30.minutes
  # Session-level statistics cover this much recent history (the heatmap
  # shows the same span); day counts, streaks, started and finished do not.
  WINDOW = 53.weeks
  # percent/hour only means something over sessions long enough to measure.
  MIN_RATE_SESSION = 5.minutes
  MIN_RATE_SESSIONS = 3
  # Day counts are grouped in SQL by quarter hour, then mapped to local days.
  BUCKET_SECONDS = 900

  Session = Struct.new(:book_id, :device_id, :source, :started_at, :ended_at, :sample_count,
    :percent_from, :percent_to) do
    # Seconds between first and last sample; nil (unknown) for one sample.
    def duration
      sample_count > 1 ? (ended_at - started_at).to_f : nil
    end

    def percent_gain
      return nil unless percent_from && percent_to

      percent_to - percent_from
    end
  end

  # +started_at+ is nil when the first record was already past the finished
  # threshold: then +finished_at+ is "on or before", and nothing is known
  # about how long it took.
  Finished = Struct.new(:book_id, :started_at, :finished_at) do
    def days_to_finish
      return nil unless started_at

      ((finished_at - started_at) / 1.day).floor
    end

    def on_or_before?
      started_at.nil?
    end
  end

  DeviceSplit = Struct.new(:device_id, :samples, :books, :sessions, :known_seconds, :last_at)

  # Cached snapshot for +user+, invalidated by any new or thinned sample, by a
  # sample changing hands and by the local date changing (streaks). A book
  # given to another reader leaves this user's count; one given to this user
  # leaves the count alone but joins nobody's series to theirs, which changes
  # the sessions, hence the sum of the samples' readers in the key.
  def self.cached(user)
    visible = ReadingSample.visible_to(user)
    newest, count, readers = visible.pick(Arel.sql("MAX(id)"), Arel.sql("COUNT(*)"), Arel.sql("SUM(user_id)"))
    key = [ "reading-history", 3, user&.id, newest, count, readers, ReadingSample.local_date(Time.current).iso8601 ]
    Rails.cache.fetch(key, expires_in: 1.day) { new(visible).load! }
  end

  # The three numbers Folio Home shows under a reader's name, from the
  # samples that are that reader's own (a shared book's Kindle reading is
  # nobody's until the book is given to somebody). nil for a reader with no
  # reading at all. Cached like .cached (one cheap query finds the key); the
  # sessions of the last week are all it needs, hence the short window.
  SUMMARY_WINDOW = 8.days

  def self.reader_summary(user)
    own = ReadingSample.where(user_id: user.id)
    newest, count = own.pick(Arel.sql("MAX(id)"), Arel.sql("COUNT(*)"))
    return nil if count.to_i.zero?

    today = ReadingSample.local_date(Time.current)
    Rails.cache.fetch([ "reader-summary", 1, user.id, newest, count, today.iso8601 ], expires_in: 1.day) do
      new(own, window: SUMMARY_WINDOW).summary(today)
    end
  end

  # +window: nil+ looks at every sample (fine for a single book).
  def initialize(scope, window: WINDOW)
    @scope = scope
    @window = window
  end

  # Forces every lazy value, then drops the relation so the object can be
  # cached. progress_points needs the relation and is not available after.
  def load!
    empty?; sample_count; sessions; days; started; finished; per_device
    known_seconds; unknown_duration_sessions; reading_rate
    @scope = nil
    self
  end

  def empty?
    @empty = !@scope.exists? if @empty.nil?
    @empty
  end

  def sample_count
    @sample_count ||= @scope.count
  end

  def sessions
    @sessions ||= session_rows.map { |book_id, device_id, source, from, to, count, percent_from, percent_to|
      Session.new(book_id, device_id, source, Time.zone.at(from), Time.zone.at(to), count, percent_from, percent_to)
    }.sort_by(&:started_at)
  end

  def recent_sessions(limit = 10)
    sessions.reverse.first(limit)
  end

  # Date => { samples:, sessions:, known_seconds: }, a plain Hash (a lookup
  # never adds a day). A session counts on the day it started.
  def days
    @days ||= begin
      table = {}
      day_sample_counts.each do |day, count|
        (table[day] ||= { samples: 0, sessions: 0, known_seconds: 0.0 })[:samples] += count
      end
      sessions.each do |session|
        entry = (table[ReadingSample.local_date(session.started_at)] ||= { samples: 0, sessions: 0, known_seconds: 0.0 })
        entry[:sessions] += 1
        entry[:known_seconds] += session.duration.to_f
      end
      table
    end
  end

  def active_days
    @active_days ||= day_sample_counts.keys.sort
  end

  # Consecutive active days ending today (or yesterday: today may not have
  # been read yet). Only days with recorded samples count.
  def current_streak(today = ReadingSample.local_date(Time.current))
    active = active_days.to_set
    cursor = active.include?(today) ? today : today - 1
    count = 0
    while active.include?(cursor)
      count += 1
      cursor -= 1
    end
    count
  end

  # { streak_days:, week_minutes:, finished_year: }: the current streak, the
  # known minutes of the sessions started in the seven local days ending
  # +today+, and the books first finished in today's local year.
  def summary(today = ReadingSample.local_date(Time.current))
    week_seconds = ((today - 6)..today).sum { |day| days.dig(day, :known_seconds).to_f }
    {
      streak_days: current_streak(today),
      week_minutes: (week_seconds / 60).round,
      finished_year: finished.count { |_book_id, at| ReadingSample.local_date(at).year == today.year }
    }
  end

  def longest_streak
    longest = run = 0
    previous = nil
    active_days.each do |day|
      run = previous && day == previous + 1 ? run + 1 : 1
      longest = [ longest, run ].max
      previous = day
    end
    longest
  end

  # { percent_per_hour:, sessions: } over sessions long enough to measure
  # that moved forward, or nil when there is too little to say anything.
  # Percent of different books are averaged, hence only a rough figure.
  def reading_rate
    return @reading_rate if defined?(@reading_rate)

    usable = sessions.select { |s| s.duration && s.duration >= MIN_RATE_SESSION && s.percent_gain.to_f.positive? }
    @reading_rate = if usable.size < MIN_RATE_SESSIONS
      nil
    else
      hours = usable.sum(&:duration) / 3600.0
      { percent_per_hour: usable.sum(&:percent_gain) / hours, sessions: usable.size }
    end
  end

  def known_seconds
    sessions.sum { |s| s.duration.to_f }
  end

  def unknown_duration_sessions
    sessions.count { |s| s.duration.nil? }
  end

  # book_id => first sample time, for books whose first record was NOT
  # already past the finished threshold.
  def started
    @started ||= first_samples.reject { |_id, (_at, percent)| past_threshold?(percent) }
      .transform_values(&:first)
  end

  # book_id => time of the first sample above the finished threshold.
  def finished
    @finished ||= @scope.reorder(nil).where("progress_percent > ?", Book::READING_FINISHED_THRESHOLD)
      .group(:book_id).minimum(:sampled_at)
  end

  # Most recent first.
  def finished_books
    finished.map { |book_id, at|
      first_at, first_percent = first_samples[book_id]
      Finished.new(book_id, past_threshold?(first_percent) ? nil : (first_at || at), at)
    }.sort_by(&:finished_at).reverse
  end

  def per_device
    @per_device ||= begin
      counts = @scope.reorder(nil).group(:device_id).count
      books = @scope.reorder(nil).group(:device_id).distinct.count(:book_id)
      last = @scope.reorder(nil).group(:device_id).maximum(:sampled_at)
      session_groups = sessions.group_by(&:device_id)
      counts.map { |device_id, samples|
        list = session_groups.fetch(device_id, [])
        DeviceSplit.new(device_id, samples, books[device_id], list.size,
          list.sum { |s| s.duration.to_f }, last[device_id])
      }.sort_by { |split| -split.samples }
    end
  end

  # [[Time, percent], ...] for one book's progress curve.
  def progress_points(book_id)
    @scope.reorder(:sampled_at, :id).where(book_id: book_id).where.not(progress_percent: nil)
      .pluck(:sampled_at, :progress_percent)
  end

  private

  # book_id => [sampled_at, progress_percent] of each book's earliest sample.
  def first_samples
    @first_samples ||= ReadingSample.from(
      @scope.reorder(nil).select(
        "book_id, sampled_at, progress_percent, " \
        "ROW_NUMBER() OVER (PARTITION BY book_id ORDER BY sampled_at, id) AS rank_in_book"
      ), :reading_samples
    ).where(rank_in_book: 1).pluck(:book_id, :sampled_at, :progress_percent)
      .to_h { |book_id, at, percent| [ book_id, [ at, percent ] ] }
  end

  def past_threshold?(percent)
    percent && percent > Book::READING_FINISHED_THRESHOLD
  end

  # Local Date => number of samples, from quarter-hour buckets counted in SQL
  # (exact for any zone whose offset is a multiple of 15 minutes).
  def day_sample_counts
    @day_sample_counts ||= @scope.reorder(nil)
      .group(Arel.sql("CAST(strftime('%s', sampled_at) AS INTEGER) / #{BUCKET_SECONDS}")).count
      .each_with_object(Hash.new(0)) { |(bucket, count), table|
        table[ReadingSample.local_date(Time.zone.at(bucket * BUCKET_SECONDS))] += count
      }.tap { |table| table.default_proc = nil; table.default = nil }
  end

  PERCENT_KEY = 100_000

  # One row per session, grouped in SQL with window functions (so a large
  # table never has to be loaded row by row): a new session starts at a
  # sample SESSION_GAP or more after the previous one of the same series
  # (book, device and reader; nobody's samples are a series of their own).
  # Percents are those of the first and last non-null sample, picked with a
  # "time * PERCENT_KEY + hundredths of a percent" key (precision 0.01, ample
  # for a 0.1 figure).
  def session_rows
    base = @scope.reorder(nil)
    base = base.where(sampled_at: @window.ago..) if @window
    base = base.select(:id, :book_id, :device_id, :user_id, :source, :progress_percent, :sampled_at)
    seconds = "CAST(strftime('%s', sampled_at) AS INTEGER)"
    series = "PARTITION BY book_id, device_id, user_id"
    key = "CASE WHEN progress_percent IS NOT NULL THEN t * #{PERCENT_KEY} + CAST(ROUND(progress_percent * 100) AS INTEGER) END"
    rows = ReadingSample.connection.select_rows(<<~SQL.squish)
      SELECT book_id, device_id, MAX(source), MIN(t), MAX(t), COUNT(*), MIN(#{key}), MAX(#{key})
      FROM (
        SELECT *, SUM(new_session) OVER (#{series} ORDER BY sampled_at, id) AS sid
        FROM (
          SELECT *, CASE WHEN prev_t IS NULL OR t - prev_t >= #{SESSION_GAP.to_i} THEN 1 ELSE 0 END AS new_session
          FROM (
            SELECT id, book_id, device_id, user_id, source, progress_percent, sampled_at, #{seconds} AS t,
              LAG(#{seconds}) OVER (#{series} ORDER BY sampled_at, id) AS prev_t
            FROM (#{base.to_sql}) AS base
          )
        )
      )
      GROUP BY book_id, device_id, user_id, sid
    SQL
    rows.map do |book_id, device_id, source, from, to, count, first_key, last_key|
      [ book_id, device_id, source, from, to, count,
        first_key && (first_key % PERCENT_KEY) / 100.0, last_key && (last_key % PERCENT_KEY) / 100.0 ]
    end
  end
end
