# One point in a reader's history of a book on one device: written only when
# the position or percent actually changed since the previous sample of that
# series (book, device and reader), so re-uploads of identical sidecar
# content add nothing. ReadingState keeps the latest row of each reader; this
# is the append-only trail the Reading page derives sessions, streaks and
# finish dates from (see ReadingHistory).
#
# A Kindle sample belongs to the reader whose sidecar it came from
# (ReadingState#reader: the state's reader, and for nobody's state whoever
# owned the book on that device when it was recorded, or nobody for a shared
# book); a web sample belongs to the user who was reading.
class ReadingSample < ApplicationRecord
  SOURCES = %w[kindle web].freeze

  # Bounded growth per series. Past MAX_PER_SERIES, samples are thinned
  # (see .thin!) down to THIN_TARGET: first/last of each day beyond
  # THIN_AFTER, then oldest-first first/last per hour, then per day. The
  # series' first sample and the first one past the finished threshold are
  # never removed, so "started" and "finished" survive any amount of reading.
  MAX_PER_SERIES = 1000
  THIN_TARGET = 800
  THIN_AFTER = 90.days

  # Percent differences below this are noise from rounding, not reading.
  PERCENT_EPSILON = 0.05

  DEFAULT_TIME_ZONE = "Europe/Rome".freeze

  belongs_to :book
  belongs_to :device
  belongs_to :user, optional: true

  validates :source, inclusion: { in: SOURCES }
  validates :sampled_at, presence: true

  scope :chronological, -> { order(:sampled_at, :id) }
  # What counts as one reader's reading: the Kindle samples that are theirs
  # or nobody's (a shared book), never another reader's, plus their own web
  # samples (never visible to anybody else, even if the user row is gone).
  # Without a user: every Kindle sample.
  scope :visible_to, ->(user) {
    if user
      where(source: "kindle", user_id: [ nil, user.id ]).or(where(source: "web", user_id: user.id))
    else
      where(source: "kindle")
    end
  }

  # Days, streaks and session times are bucketed in one deliberate zone
  # (FOLIO_TIME_ZONE, default Europe/Rome) instead of the app's UTC default.
  def self.zone
    name = ENV["FOLIO_TIME_ZONE"].presence || DEFAULT_TIME_ZONE
    ActiveSupport::TimeZone[name] || ActiveSupport::TimeZone[DEFAULT_TIME_ZONE]
  end

  def self.local_date(time)
    time.in_time_zone(zone).to_date
  end

  # The server never trusts a device clock past its own: a reported mtime in
  # the future is clamped to +received_at+ (and never later than now).
  def self.clamp_time(reported, received_at: Time.current)
    ceiling = [ received_at, Time.current ].compact.min
    [ reported, ceiling ].min
  end

  # Appends a sample unless it is a repeat of the previous one of its series
  # (or carries no position information at all). Returns the sample written,
  # or nil when nothing was recorded.
  #
  # The comparison is against the sample recorded LAST (by id), and
  # sampled_at never goes backwards within a series, so a device whose clock
  # is behind cannot turn identical re-uploads into new samples.
  #
  # +min_interval+ (seconds) is for the web reader, which reports every page
  # turn: a move that follows the previous sample too closely updates that
  # sample's position in place instead of being dropped, so the last page of
  # a sitting (the finishing one included) is never lost.
  #
  # +user+ is who the sample belongs to, and part of what a series is: every
  # web user writes under the one web device, and several readers keep a
  # bookmark each in one book on one Kindle. Two of them taking turns are two
  # series, each compared with its own last sample, so handing the Kindle
  # over records nothing and neither reader's position reads as the other's
  # reading. (A book given to somebody takes nobody's samples along, see
  # .attribute_unowned!, so an unchanged position stays a repeat.)
  def self.record(book:, device:, reported_at:, progress_percent:, last_position:, source:,
                  received_at: Time.current, user: nil, min_interval: nil)
    return nil if progress_percent.nil? && last_position.nil?

    sampled_at = clamp_time(reported_at, received_at: received_at)
    previous = where(book_id: book.id, device_id: device.id, user_id: user&.id).order(:id).last
    sampled_at = [ sampled_at, previous.sampled_at ].max if previous
    return nil if previous && same_reading?(previous, progress_percent, last_position)

    if previous && min_interval && (sampled_at - previous.sampled_at) < min_interval
      previous.update!(progress_percent: progress_percent, last_position: last_position)
      return previous
    end

    sample = create!(
      book: book, device: device, user: user, sampled_at: sampled_at,
      content_mtime: reported_at, progress_percent: progress_percent,
      last_position: last_position, source: source
    )
    thin!(book.id, device.id, user&.id)
    sample
  end

  # Positions decide when both samples have one (the percent is a server-side
  # estimate that moves when the Kindle file changes, without any reading);
  # the percent decides for sources without a position (web).
  def self.same_reading?(previous, percent, position)
    return previous.last_position == position if previous.last_position && position
    return false unless previous.last_position == position

    if previous.progress_percent.nil? || percent.nil?
      previous.progress_percent.nil? && percent.nil?
    else
      (previous.progress_percent - percent).abs < PERCENT_EPSILON
    end
  end

  # Keeps one series (book, device and reader; nil is nobody's) at or below
  # MAX_PER_SERIES. Never deletes the series' first sample nor the first one
  # above the finished threshold.
  def self.thin!(book_id, device_id, user_id = nil)
    series = where(book_id: book_id, device_id: device_id, user_id: user_id)
    return unless series.count > MAX_PER_SERIES

    rows = series.order(:sampled_at, :id).pluck(:id, :sampled_at, :progress_percent)
    keep = Set[rows.first[0]]
    crossing = rows.find { |_id, _at, percent| percent && percent > Book::READING_FINISHED_THRESHOLD }
    keep << crossing[0] if crossing

    doomed = Set.new
    cutoff = THIN_AFTER.ago
    collapse(rows.select { |_id, at, _p| at < cutoff }, keep, doomed) { |at| local_date(at) }

    %i[hour day].each do |unit|
      break if rows.size - doomed.size <= THIN_TARGET

      live = rows.reject { |row| doomed.include?(row[0]) }
      collapse(live, keep, doomed, until_size: THIN_TARGET, total: rows.size) do |at|
        local = at.in_time_zone(zone)
        unit == :hour ? [ local.to_date, local.hour ] : local.to_date
      end
    end

    excess = rows.size - doomed.size - MAX_PER_SERIES
    if excess.positive?
      rows.each do |id, _at, _p|
        break if excess <= 0
        next if keep.include?(id) || doomed.include?(id)

        doomed << id
        excess -= 1
      end
    end
    where(id: doomed.to_a).delete_all if doomed.any?
  end

  # Marks everything but the first and last row of each bucket (oldest bucket
  # first) as doomed, skipping +keep+; stops early once the series is down to
  # +until_size+.
  def self.collapse(rows, keep, doomed, until_size: nil, total: nil)
    rows.group_by { |_id, at, _p| yield(at) }.each_value do |list|
      break if until_size && total - doomed.size <= until_size

      list[1...-1].to_a.each { |id, _at, _p| doomed << id unless keep.include?(id) }
    end
  end

  # Idempotent initial sample for a ReadingState (backfill and the parse
  # hook share this). Web-device states are derived from web positions and
  # are sampled from those instead, never from the rewritten bundle. The
  # sample is the state's reader's (ReadingState#reader, as of now).
  def self.record_from_state(state)
    return nil if state.device.kind == "web"

    record(
      book: state.book, device: state.device, reported_at: state.content_mtime,
      received_at: state.updated_at || Time.current,
      progress_percent: state.progress_percent, last_position: state.last_position,
      source: "kindle", user: state.reader
    )
  end

  # A book on a Kindle got an owner: what that device recorded of it for
  # nobody is the new owner's reading from now on.
  def self.attribute_unowned!(book_id:, device_id:, user:)
    where(book_id: book_id, device_id: device_id, source: "kindle", user_id: nil).update_all(user_id: user.id)
  end
end
