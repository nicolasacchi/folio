require "resolv"

# Telemetry the daemon POSTs after every sync pass: storage, battery,
# firmware, the sync report, and the list of books it actually has on
# disk. Keeps the device page truthful and drives the removals nobody asks for:
# of books whose days there are over, and of books that make room.
class Api::V1::DeviceStatusesController < Api::V1::BaseController
  # Server-side caps: the daemon's own limits are a courtesy, never trusted.
  MAX_ERROR_MESSAGES = 10
  MAX_ERROR_MESSAGE_LENGTH = 300
  MAX_SKIPPED = 50
  MAX_ORPHANS = 50
  MAX_ID_LENGTH = 64
  MAX_FILENAME_LENGTH = 255
  # Seconds; beyond a decade the number is garbage, not skew.
  MAX_CLOCK_SKEW = 10.years.to_i
  SKIP_REASONS = %w[
    low_space auto_download_off removals_off sdr_apply_off filename_collision
    book_in_use clock_skew unsafe_path too_large
  ].freeze
  FEATURES = %w[
    sdr_push sdr_apply removals thumbnails lipc clippings auto_download hardening home catalog positions
    fullscreen children resume keep_places vocabulary
  ].freeze

  def create
    # One transaction: a report that fails late must not leave a
    # half-applied device row behind.
    ActiveRecord::Base.transaction do
      update_device!
      record_sync! unless reported_paused?
      # A paused device has stood still: its list proves nothing and the
      # owner's eviction/auto-evict machinery has nothing to act on.
      unless reported_paused?
        reconcile_on_device_books!
        if current_device.keeps_books?
          withdraw_evictions!
        else
          Deliveries::Expiry.reconsider(current_device.deliveries)
          Deliveries::Expiry.call(current_device) if everything_sent?
          auto_evict! if current_device.auto_evict?
        end
      end
    end
    SettleKindleLookupsJob.request(current_device)

    render json: {
      ok: true,
      low_space: current_device.low_space?,
      evictions_pending: current_device.deliveries.evict_requested.count
    }
  end

  private

  MAX_BYTES = 2**50
  MAX_COUNT = 10**9

  def reported_paused?
    ActiveModel::Type::Boolean.new.cast(params[:paused]) == true
  end

  # Has what was read and noted on the Kindle until now reached Folio? The list of
  # books is only there after a pass that ran to its end, and an upload that
  # failed is one of its errors.
  def everything_sent?
    sync = params[:sync]
    params[:books].is_a?(Array) && sync.respond_to?(:key?) && bounded_integer(sync[:errors], MAX_COUNT) == 0
  end

  def update_device!
    attrs = { status_reported_at: Time.current }
    attrs[:last_sync_at] = Time.current unless reported_paused?
    free = bounded_integer(params[:free_bytes], MAX_BYTES, minimum: 0)
    total = bounded_integer(params[:total_bytes], MAX_BYTES, minimum: 0)
    battery = bounded_integer(params[:battery_percent], 100, minimum: 0)
    attrs[:free_bytes] = free unless free.nil?
    attrs[:total_bytes] = total unless total.nil?
    attrs[:battery_percent] = battery unless battery.nil?
    attrs[:firmware_version] = printable(params[:firmware_version], 100) if params[:firmware_version].present?
    attrs[:serial] = printable(params[:serial], 100) if params[:serial].present?
    attrs[:kindled_version] = printable(params[:kindled_version], 40) if params[:kindled_version].present?
    attrs[:lan_address] = reported_lan_address if params.key?(:lan_address)
    # Reader/experiment reconciliation the daemon just performed on-device.
    if params[:reader_mode].present?
      attrs[:reader_mode] = printable(params[:reader_mode], 20)
      attrs[:experiments_frozen] = ActiveModel::Type::Boolean.new.cast(params[:experiments_frozen])
      attrs[:reader_settings_applied_at] = Time.current
    end
    attrs.merge!(reported_daemon_state)
    current_device.update!(attrs)
  end

  # nil also when the Kindle has none at the moment: the old one may be another
  # device's by now.
  def reported_lan_address
    address = params[:lan_address]
    address if address.is_a?(String) && Resolv::IPv4::Regex.match?(address)
  end

  # Optional v4 fields: only the ones present are touched, so an older
  # daemon never blanks what a newer one reported.
  def reported_daemon_state
    attrs = {}
    attrs[:daemon_paused] = ActiveModel::Type::Boolean.new.cast(params[:paused]) if params.key?(:paused)
    skew = bounded_integer(params[:clock_skew_secs], MAX_CLOCK_SKEW)
    attrs[:clock_skew_secs] = skew unless skew.nil?
    attrs[:daemon_features] = reported_features if params[:features].respond_to?(:key?)
    attrs[:orphans] = reported_orphans if params[:orphans].is_a?(Array)
    attrs
  end

  def reported_features
    FEATURES.each_with_object({}) do |name, features|
      features[name] = ActiveModel::Type::Boolean.new.cast(params[:features][name]) if params[:features].key?(name)
    end
  end

  def reported_orphans
    params[:orphans].lazy.filter_map { |entry|
      next unless entry.respond_to?(:key?)

      id = printable(entry[:id], MAX_ID_LENGTH)
      { "id" => id, "filename" => printable(entry[:filename], MAX_FILENAME_LENGTH) } if id.present?
    }.first(MAX_ORPHANS)
  end

  # Only a real integer (or its decimal string) counts; anything else,
  # including a hash or array smuggled into the field, is ignored.
  def bounded_integer(value, limit, minimum: -limit)
    number =
      case value
      when Integer then value
      when String then Integer(value, 10, exception: false)
      end
    number&.clamp(minimum, limit)
  end

  def reported_error_messages(report)
    return [] unless report[:error_messages].is_a?(Array)

    report[:error_messages].first(MAX_ERROR_MESSAGES).filter_map do |message|
      next unless message.is_a?(String)

      printable(message, MAX_ERROR_MESSAGE_LENGTH).presence
    end
  end

  def reported_skipped(report)
    return [] unless report[:skipped].is_a?(Array)

    report[:skipped].lazy.filter_map { |entry|
      next unless entry.respond_to?(:key?)

      id = printable(entry[:id], MAX_ID_LENGTH)
      reason = entry[:reason].to_s
      { "id" => id, "reason" => reason } if id.present? && SKIP_REASONS.include?(reason)
    }.first(MAX_SKIPPED)
  end

  # /proc/usid and friends can carry trailing NULs; keep stored values clean.
  def printable(value, max)
    value.to_s.scrub.gsub(/[^[:print:]]/, "").strip.first(max)
  end

  def record_sync!
    raw = params[:sync]
    report = raw
    return unless report.is_a?(ActionController::Parameters) || report.is_a?(Hash)

    count = ->(key) { bounded_integer(report[key], MAX_COUNT, minimum: 0) || 0 }
    current_device.device_syncs.create!(
      downloaded_count: count.call(:downloaded),
      sdr_pushed_count: count.call(:sdr_pushed),
      sdr_applied_count: count.call(:sdr_applied),
      removed_count: count.call(:removed),
      error_count: count.call(:errors),
      error_messages: reported_error_messages(raw),
      skipped: reported_skipped(raw),
      duration_ms: bounded_integer(report[:duration_ms], MAX_COUNT, minimum: 0),
      free_bytes: current_device.free_bytes,
      battery_percent: current_device.battery_percent
    )
    prune_sync_history!
  end

  # The daemon reports what is really on disk. Deliveries the device no
  # longer has (user deleted on-device, factory reset…) get closed out;
  # pending ones it does have get their delivered stamp back-filled.
  def reconcile_on_device_books!
    # No `books` key = the daemon could not vouch for a complete list (a
    # paused, frozen, aborted or first pass): nothing is concluded.
    return unless params[:books].is_a?(Array)

    reported = params[:books].filter_map { |b| printable(b[:id], MAX_ID_LENGTH).presence if b.respond_to?(:key?) }.to_set
    # Books the daemon found on disk that this manifest no longer lists are
    # still on the device, whatever the list says.
    reported.merge(reported_orphans.map { |orphan| orphan["id"] }) if params[:orphans].is_a?(Array)
    return if reported.empty? && current_device.deliveries.on_device.none?

    # Items the daemon listed but deliberately did not fetch or place this
    # pass (auto download off, low space, a file name collision...): the book
    # is missing because of the device's own switches, not because the owner
    # deleted it, so its delivery is queued again rather than closed.
    skipped = params[:sync].respond_to?(:key?) ? reported_skipped(params[:sync]).to_set { |entry| entry["id"] } : Set.new

    current_device.deliveries.active.includes(book: :book_files).find_each do |delivery|
      on_device = reported.include?(delivery.book.public_id)
      # A book the manifest could not list (no Kindle file, library mount
      # away) was left out by the server's own doing: the device holding it
      # is not evidence that it is gone.
      omitted = delivery.book.kindle_file.nil?
      if delivery.delivered? && !on_device && skipped.include?(delivery.book.public_id) &&
          !delivery.evict_requested?
        delivery.update!(delivered_at: nil)
      elsif delivery.delivered? && !on_device && !omitted && !delivery.evict_requested? &&
          delivery.delivered_at < 1.hour.ago
        # Not a race with an in-flight pass: the book has really vanished
        # from the device (deleted on-device, reset…).
        delivery.update!(removed_at: Time.current, evict_reason: "missing on device")
      elsif !delivery.delivered? && on_device
        delivery.update!(delivered_at: Time.current)
      end
    end
  end

  # A daemon that says it deletes nothing will not act on the removals asked
  # of it before it said so. A book with a removal pending is not among the
  # manifest's items, and the daemon syncs the page and the notes of those
  # only: the request is taken back, and the book is an ordinary one again.
  def withdraw_evictions!
    current_device.deliveries.evict_requested.find_each(&:withdraw_eviction!)
  end

  def auto_evict!
    current_device.eviction_plan.each do |suggestion|
      suggestion.delivery.request_eviction!("auto: #{suggestion.reason}")
    end
  end

  # Keep a generous but bounded history per device.
  def prune_sync_history!
    ids = current_device.device_syncs.order(created_at: :desc).offset(500).pluck(:id)
    DeviceSync.where(id: ids).delete_all if ids.any?
  end
end
