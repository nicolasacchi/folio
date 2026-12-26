class User < ApplicationRecord
  # The longest name the Kindle's People screen draws.
  NAME_MAX = 24

  has_secure_password
  has_many :sessions, dependent: :destroy
  has_many :reader_positions, dependent: :destroy
  # Reading on a Kindle stays in the household's history when its reader
  # goes (it becomes nobody's again); web samples are private and go too.
  before_destroy { reading_samples.where(source: "kindle").update_all(user_id: nil) }
  has_many :reading_samples, dependent: :delete_all
  # The reader's bookmarks (sidecar states): see ReadingState#release! for
  # what becomes of each when the reader goes.
  before_destroy { reading_states.includes(:book, :device).find_each(&:release!) }
  has_many :reading_states
  has_many :vocab_entries, dependent: :destroy
  # The highlights and notes this reader made stay in the household, as
  # nobody's.
  has_many :annotations, dependent: :nullify
  has_many :owned_devices, class_name: "Device", foreign_key: :main_user_id, inverse_of: :main_user, dependent: :nullify
  # The books on Kindles that are this reader's (see Delivery#owner); they
  # become shared when the reader goes.
  has_many :deliveries, inverse_of: :owner, dependent: :nullify
  # The books a parent added to this child's catalog or hid from it (see
  # ChildCatalog).
  has_many :child_books, dependent: :delete_all
  # The programs that send books as this reader and read their notes. A child
  # has none.
  has_many :import_tokens, dependent: :delete_all
  after_update { import_tokens.delete_all if saved_change_to_child? && child? }
  belongs_to :preferred_device, class_name: "Device", optional: true

  normalizes :email_address, with: ->(e) { e.strip.downcase }
  normalizes :name, with: ->(name) { name.strip }

  before_validation :name_from_email, on: :create

  # The name is what a person is called everywhere (the web, the Kindle's
  # People screen); the email is only for signing in.
  validates :name, presence: true, length: { maximum: NAME_MAX },
                   format: { without: /[[:cntrl:]]/, message: "must not contain control characters" }

  scope :by_name, -> { order(Arel.sql("lower(name)"), :id) }

  # A child is a reader whose Kindle shows only the books of ChildCatalog, and
  # who does not sign in: any web session can become any reader.
  scope :children, -> { where(child: true) }

  validate :child_is_not_admin

  # The categories a child's catalog starts from; an empty list means only the
  # books a parent added.
  serialize :child_categories, coder: JSON

  def child_categories=(list)
    super(Array(list).map(&:to_s).compact_blank.uniq)
  end

  # The user an email and a password belong to, or nil: the one way to sign in,
  # on the website and through OPDS. A child's right password is no better than
  # a wrong one.
  def self.authenticate_grown_up(attributes)
    user = authenticate_by(attributes)
    user unless user&.child?
  end

  # "serena@example.com" is called "Serena" until somebody names her.
  def self.name_for_email(email)
    email.to_s.split("@").first.to_s.strip.capitalize.first(NAME_MAX)
  end

  serialize :reader_preferences, coder: JSON

  # Keys and defaults mirror the web reader's JS DEFAULT_SETTINGS.
  DEFAULT_READER_PREFERENCES = {
    "fontSize" => 100,
    "lineHeight" => 1.5,
    "margin" => 24,
    "theme" => "light",
    "flow" => "paginated",
    "fontFamily" => "publisher",
    "justify" => false,
    "hyphenate" => true,
    "keepScreenOn" => true,
    "pageMode" => "fit"
  }.freeze

  FONT_FAMILIES = %w[publisher serif sans literata bitter garamond atkinson opendyslexic].freeze
  THEMES = %w[light sepia dark].freeze
  FLOWS = %w[paginated scrolled].freeze
  PAGE_MODES = %w[fit zoom].freeze

  validate :preferred_device_must_be_physical, if: -> { preferred_device_id.present? }

  def reader_preferences
    raw = super
    stored = raw.is_a?(Hash) ? raw : {}
    DEFAULT_READER_PREFERENCES.merge(stored.stringify_keys.slice(*DEFAULT_READER_PREFERENCES.keys))
  end

  def update_reader_preferences!(attrs)
    sanitized = sanitize_reader_preferences(attrs)
    current = (self[:reader_preferences].is_a?(Hash) ? self[:reader_preferences] : {}).stringify_keys
    update!(reader_preferences: current.merge(sanitized))
    reader_preferences
  end

  # updated_at says when what a Kindle is told about a reader changed: its
  # probe (Device#queue_version) and a child's cached picks and quote follow
  # it. A new font, password, e-mail address or preferred Kindle is saved
  # without moving it.
  def save(**options) = super(touch: told_to_kindles?, **options)
  def save!(**options) = super(touch: told_to_kindles?, **options)

  def preferred_kindle
    device = preferred_device
    device if device&.kind == "kindle"
  end

  # The Kindle that is meant when none is named: the one this reader chose, else
  # the only one in use, else the only one there is (it may be new, or asleep in
  # a drawer). Nil when it could be one of several.
  def default_kindle
    return preferred_kindle if preferred_kindle

    in_use = Device.recently_seen.limit(2).to_a
    kindles = in_use.any? ? in_use : Device.physical.limit(2).to_a
    kindles.first if kindles.one?
  end

  private

  def told_to_kindles?
    will_save_change_to_name? || will_save_change_to_child? || will_save_change_to_child_categories?
  end

  def name_from_email
    self.name = self.class.name_for_email(email_address) if name.blank?
  end

  def child_is_not_admin
    errors.add(:base, "An admin cannot be a child.") if child? && admin?
  end

  def preferred_device_must_be_physical
    return if preferred_device&.kind == "kindle"

    errors.add(:preferred_device, "must be a physical Kindle")
  end

  def sanitize_reader_preferences(attrs)
    return {} if attrs.blank?

    hash = attrs.respond_to?(:to_unsafe_h) ? attrs.to_unsafe_h : attrs
    hash = hash.to_h if hash.respond_to?(:to_h)
    return {} unless hash.is_a?(Hash)

    out = {}
    hash.each do |key, value|
      key = key.to_s
      next unless DEFAULT_READER_PREFERENCES.key?(key)

      case key
      when "fontSize"
        n = coerce_number(value)
        out[key] = n.round.clamp(70, 200) if n
      when "lineHeight"
        n = coerce_number(value)
        out[key] = n.clamp(1.2, 2.4) if n
      when "margin"
        n = coerce_number(value)
        out[key] = n.round.clamp(0, 64) if n
      when "theme"
        s = value.to_s
        out[key] = s if THEMES.include?(s)
      when "flow"
        s = value.to_s
        out[key] = s if FLOWS.include?(s)
      when "pageMode"
        s = value.to_s
        out[key] = s if PAGE_MODES.include?(s)
      when "fontFamily"
        s = value.to_s
        out[key] = s if FONT_FAMILIES.include?(s)
      when "justify", "hyphenate", "keepScreenOn"
        b = coerce_boolean(value)
        out[key] = b unless b.nil?
      end
    end
    out
  end

  def coerce_number(value)
    return value if value.is_a?(Numeric)
    Float(value)
  rescue ArgumentError, TypeError
    nil
  end

  def coerce_boolean(value)
    case value
    when true, false then value
    when "true", "1", 1 then true
    when "false", "0", 0 then false
    else nil
    end
  end
end
