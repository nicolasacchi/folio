class Device < ApplicationRecord
  has_many :reading_states, dependent: :destroy
  has_many :reading_samples, dependent: :delete_all
  has_many :deliveries, dependent: :destroy
  has_many :queued_books, through: :deliveries, source: :book
  has_many :device_syncs, dependent: :destroy
  has_many :annotations, dependent: :destroy
  belongs_to :main_user, class_name: "User", optional: true, inverse_of: :owned_devices

  # Holds the plaintext token in memory only, right after generation — it
  # is never persisted (see #assign_token). Populated on create so the UI
  # can display it exactly once; nil on every subsequently loaded record.
  attr_accessor :raw_token

  before_validation :assign_token, on: :create

  validates :name, presence: true, uniqueness: true
  validates :token_digest, presence: true, uniqueness: true
  validates :low_space_threshold_mb, numericality: { greater_than: 0 }
  validate :main_user_only_on_physical, if: -> { main_user_id.present? }

  # The four digits this Kindle asks for before it leaves a child's profile for
  # a grown-up's. Optional: blank, one tap is enough.
  normalizes :leave_code, with: ->(code) { code.strip.presence }
  validates :leave_code, format: { with: /\A[0-9]{4}\z/, message: "must be four digits" }, allow_nil: true

  broadcasts_refreshes_to ->(_device) { "devices" }

  # Real hardware synced via the device API, vs. the single synthetic "web"
  # device that owns rows the in-browser reader writes (see .web_reader!).
  scope :physical, -> { where(kind: "kindle") }
  scope :web, -> { where(kind: "web") }
  # Kindles in use: their daemon has asked for something lately.
  scope :recently_seen, -> { physical.where(last_seen_at: 30.days.ago..) }
  # Kindles whose daemon last said that it opens a book where its reader left
  # it on the website.
  scope :resuming, -> { physical.where("json_extract(devices.daemon_features, '$.resume') = 1") }

  # We store only this digest, never the plaintext token (see #assign_token
  # and #authenticate_by_token) — a leaked database dump can't be replayed
  # against the device API. Must stay byte-identical between the plaintext
  # -> digest migration backfill and runtime lookups here.
  def self.digest_token(raw)
    Digest::SHA256.hexdigest(raw)
  end

  # Device API auth entry point (see Api::V1::BaseController) — looks a
  # device up by the digest of the raw token the daemon sent, never by
  # the raw token itself (we don't have it to compare against).
  def self.authenticate_by_token(raw)
    return nil if raw.blank?

    find_by(token_digest: digest_token(raw))
  end

  # The one Device row the web reader writes annotations/positions under.
  # Never appears in device-management UI (see Device.physical usages).
  def self.web_reader!
    find_or_create_by!(kind: "web") do |d|
      d.name = "Folio Web"
      raw = SecureRandom.hex(24)
      d.raw_token = raw
      d.token_digest = digest_token(raw)
    end
  end

  # Replaces the token at once: the old digest stops authenticating on the
  # next request. The plaintext is left in #raw_token so the caller can show
  # it exactly once, like at creation. Only the digest is ever stored.
  def regenerate_token!
    raw = SecureRandom.hex(20)
    update!(token_digest: self.class.digest_token(raw))
    self.raw_token = raw
  end

  # Does the Kindle catalog (the device-token API under /api/v1/catalog)
  # answer this device? Needs a physical Kindle and the owner's switch.
  def catalog_available? = kind == "kindle" && catalog_enabled?

  # The leave code as the manifest carries it, for kindled to compare what was
  # typed with. A digest only keeps the code from being read at a glance on the
  # Kindle's USB drive: four digits are found by trying them all.
  def leave_code_digest
    leave_code && Digest::SHA256.hexdigest("folio leave code\0#{leave_code}")
  end

  # Does this Kindle's daemon keep a child to their own books on its own pages,
  # and ask for the leave code? The catalog is filtered by Folio in any case.
  def children_supported? = daemon_features.is_a?(Hash) && daemon_features["children"] == true

  # Does this Kindle's daemon open a book where its reader left it on the
  # website? Same question as the scope .resuming.
  def resumes? = daemon_features.is_a?(Hash) && daemon_features["resume"] == true

  # What the daemon last reported for its `removals` switch: true, false, or
  # nil when it never reported (an older daemon, or no report yet).
  def reported_removals
    features = daemon_features
    features.is_a?(Hash) ? features["removals"] : nil
  end

  # Does this Kindle's daemon delete no book Folio asks it to remove? Only
  # when it said so (REMOVALS=0 in its config): one that never reported the
  # switch gets the benefit of the doubt.
  def keeps_books? = reported_removals == false

  # Can a book leave this Kindle by itself when its days there are over
  # (Deliveries::Expiry)? Not when the daemon deletes nothing, and not when it
  # keeps the reading to itself (SDR_PUSH=0): Folio would not hear that somebody
  # is in the middle of the book, or made a note in it.
  def lets_books_expire?
    !keeps_books? && !(daemon_features.is_a?(Hash) && daemon_features["sdr_push"] == false)
  end

  def touch_last_seen!
    # Avoid a write on every API call.
    update_column(:last_seen_at, Time.current) if last_seen_at.nil? || last_seen_at < 1.minute.ago
  rescue ActiveRecord::StatementTimeout
    # Telemetry only — never fail a request because this write was locked out.
  end

  # Beyond this the device's clock disagrees with the server enough to
  # confuse "latest reading state wins" (sidecar mtimes) and token/TLS checks.
  CLOCK_SKEW_WARNING_SECS = 120

  def clock_skewed?
    clock_skew_secs.present? && clock_skew_secs.abs > CLOCK_SKEW_WARNING_SECS
  end

  # Names of the daemon features its config reports as on / off.
  def enabled_daemon_features = (daemon_features || {}).select { |_, on| on }.keys
  def disabled_daemon_features = (daemon_features || {}).reject { |_, on| on }.keys

  def storage_known? = free_bytes.present? && total_bytes.present? && total_bytes.positive?

  def used_bytes
    storage_known? ? total_bytes - free_bytes : nil
  end

  def free_percent
    storage_known? ? (free_bytes * 100.0 / total_bytes) : nil
  end

  def low_space_threshold_bytes
    low_space_threshold_mb.to_i * 1024 * 1024
  end

  def low_space?
    storage_known? && free_bytes < low_space_threshold_bytes
  end

  # Bytes the pending queue will consume once downloaded.
  def pending_bytes
    deliveries.pending.includes(book: :book_files).sum { |d| d.book.kindle_file&.size.to_i }
  end

  def eviction_plan
    Library::EvictionPlanner.new(self).plan
  end

  # book_id => the filename this device is told to store each active
  # delivery under (manifest items, removals and the file download's
  # Content-Disposition all use this one map). Two books on one Kindle must
  # never share a destination or a sidecar: the daemon derives the .sdr and
  # .part names from the filename stem, and the Kindle's userstore is a
  # case-insensitive FAT volume, so uniqueness is judged on the lowercased
  # stem.
  #
  # A name is STICKY: whether a delivery carries the " [<first 6 of
  # public_id>]" suffix is decided once — when it becomes active with a Kindle
  # file (Delivery#claim_filename), or, if the book had no file yet or the row
  # predates the column (NULL), the first time a name exists for it, in
  # creation order against the rows already decided here — and stored. It is
  # kept until the delivery is removed. Deriving it from creation order on
  # every request would rename a book already on the Kindle whenever another
  # delivery was removed, re-sent or converted — and the daemon would
  # overwrite or orphan it. If a stored plain name has since come to share a
  # stem with another delivery (a changed variant or file), the later one is
  # suffixed for as long as that lasts: two books never share a destination.
  def delivery_filenames(except: nil)
    rows = deliveries.active.includes(book: :book_files).order(:created_at, :id).to_a
    rows.reject! { |delivery| delivery.book_id == except.book_id } if except
    names = {}
    taken = Set.new
    plain_name = lambda do |delivery|
      (delivery.book.kindle_file || delivery.book.protected_kindle_file)&.delivery_filename(variant: delivery.variant).presence
    end
    suffixed = lambda do |delivery, name|
      extension = File.extname(name)
      "#{File.basename(name, extension)} [#{delivery.book.public_id.to_s.first(6)}]#{extension}"
    end
    claim = lambda do |delivery, name|
      taken << filename_stem_key(name)
      names[delivery.book_id] = name
    end

    # Suffixed ones first: they never claim a plain name.
    rows.select { |delivery| delivery.disambiguated == true }.each do |delivery|
      name = plain_name.(delivery)
      claim.(delivery, suffixed.(delivery, name)) if name
    end
    # Then the plain ones decided earlier, then the undecided ones in creation
    # order, which get their decision stored. Deciding after the others means
    # an undecided older row can never take a plain name from a book already
    # sitting on the Kindle.
    decided_plain, undecided = rows.reject { |delivery| delivery.disambiguated == true }
                                   .partition { |delivery| !delivery.disambiguated.nil? }
    (decided_plain + undecided).each do |delivery|
      name = plain_name.(delivery)
      next unless name

      collides = taken.include?(filename_stem_key(name))
      delivery.update_columns(disambiguated: collides) if delivery.disambiguated.nil?
      claim.(delivery, collides ? suffixed.(delivery, name) : name)
    end
    names
  end

  # Does another active delivery already hold a file name with this stem?
  def filename_stem_taken?(name, except: nil)
    key = filename_stem_key(name)
    delivery_filenames(except: except).values.any? { |held| filename_stem_key(held) == key }
  end

  # The reader/experiment policy the manifest carries to the daemon, which
  # pins the modern (KPP) reader and freezes Amazon's weblab experiments
  # on-device. See docs/kindle-519-kpp-reader-routing.html.
  def manifest_settings
    { modern_reader: modern_reader_pinned, freeze_experiments: freeze_experiments }
  end

  # Does what the daemon last reported match the policy we asked for? Drives
  # the "pending / applied" badge on the device page. When the reader is
  # pinned, "kpp_pending" still counts as applied — the marker is in place;
  # we're only waiting on Amazon's format-migration weblab (out of our hands).
  def reader_settings_applied?
    return false if reader_settings_applied_at.nil?
    # kindled with hardening off on the device reports "unknown" and manages
    # nothing; with nothing requested either, there is nothing pending.
    return true if reader_mode == "unknown" && !modern_reader_pinned && !freeze_experiments

    reader_applied =
      if modern_reader_pinned
        reader_mode.in?(%w[kpp kpp_pending])
      else
        reader_mode == "legacy"
      end
    reader_applied && experiments_frozen == freeze_experiments
  end

  # Human summary of what a book actually opens in on the device.
  def reader_mode_label
    case reader_mode
    when "kpp"         then "modern reader active"
    when "kpp_pending" then "modern reader pinned — waiting on Amazon's format-migration rollout"
    when "legacy"      then "legacy reader (no back/home buttons)"
    when "unknown"     then "not managed — hardening is off on the device"
    else "not yet reported"
    end
  end

  # A cheap fingerprint of "would a sync do anything?": the newest change
  # across this device's deliveries, the files of its queued books
  # (preparation bumps them), those books' reading states (another device's
  # progress), and what a Kindle is told of the readers (User#told_to_kindles?:
  # one renamed, marked as a child or no longer one; a book hidden from a
  # child, or added, touches the child). For a Kindle that opens books at the
  # website's place, also where its books were left there (WEB_PLACE_QUIET).
  # The daemon compares it between full syncs to get near-realtime pickup
  # without full manifest polls.
  #
  # The daemon syncs at every other value, a smaller one too, so the newest
  # change never goes back (queue_mark), whatever is turned over or deleted.
  def queue_version
    book_ids = deliveries.active.select(:book_id)
    states = ReadingState.where(book_id: book_ids)
    # Same consent filter as the manifest: web-reader write-backs do not
    # wake a device that did not opt in to them.
    states = states.where.not(device_id: Device.web.select(:id)) unless reader_writeback?
    newest = [
      deliveries.maximum(:updated_at),
      BookFile.where(book_id: book_ids).maximum(:updated_at),
      states.maximum(:updated_at),
      (User.maximum(:updated_at) if reader_profiles?),
      (web_place_at_rest(book_ids) if reader_profiles? && resumes?)
    ].compact.max.to_i
    newest = keep_queue_mark(newest)
    # The pause switch is part of the fingerprint (low bit), so a pause can be
    # picked up by the daemon's next probe (LIPC=1 with the fast poll on)
    # instead of its next full pass. An unpause is not hurried: a daemon that
    # saw `paused` sleeps one plain poll interval. Not `updated_at`: every
    # status report touches that.
    (newest * 2) + (paused? ? 1 : 0)
  end

  # How long a reader has not turned a page on the website before
  # #queue_version counts the place. An hour of reading beside a Kindle that is
  # awake costs it one sync, when they stop, and one more for every pause (or
  # page) longer than this: twelve at the very most. It may be long, because
  # a Kindle asks for the place itself when a book is opened (ResumesController);
  # the sync is for the percent on its home page and for opening offline.
  WEB_PLACE_QUIET = 5.minutes

  private

  # When the last place to come to rest did so: news from then on, not from the
  # page turn, which other news may have overtaken by now.
  def web_place_at_rest(book_ids)
    last = Reader::WebPlace.places.where(book_id: book_ids, updated_at: ..WEB_PLACE_QUIET.ago).maximum(:updated_at)
    last && last + WEB_PLACE_QUIET
  end

  # The larger of +newest+ and the mark, which moves up to it.
  def keep_queue_mark(newest)
    return queue_mark if newest <= queue_mark

    self.class.where(id: id, queue_mark: ...newest).update_all(queue_mark: newest)
    newest
  end

  def filename_stem_key(name) = File.basename(name, ".*").downcase

  def main_user_only_on_physical
    return if kind == "kindle"

    errors.add(:main_user, "can only be set on a physical Kindle")
  end

  def assign_token
    return if token_digest.present?

    raw = SecureRandom.hex(20)
    self.raw_token = raw
    self.token_digest = self.class.digest_token(raw)
  end
end
