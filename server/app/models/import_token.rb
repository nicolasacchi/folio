# What a program shows to send books to the library (Api::V1::LibraryController).
# It allows adding books, replacing the ones that were sent this way, sending
# them to its reader's Kindle, listing them, and reading its reader's own
# highlights and notes in them; nothing else. Only the digest is stored, as for a
# Device.
class ImportToken < ApplicationRecord
  NAME_MAX = 60

  # Whose books it sends, the reader they belong to on a Kindle, and whose notes
  # it may read. Never a child: one who becomes a child loses theirs (User).
  belongs_to :user

  # The plaintext, in memory only and only right after creation, so that the
  # Users page can show it once.
  attr_accessor :raw_token

  before_validation :assign_token, on: :create

  validates :name, presence: true, length: { maximum: NAME_MAX }
  validates :token_digest, presence: true, uniqueness: true
  validate :reader_is_a_grown_up

  scope :by_name, -> { order(Arel.sql("lower(name)"), :id) }

  def self.digest_token(raw) = Digest::SHA256.hexdigest(raw)

  # The token a raw one belongs to, or nil.
  def self.authenticate(raw)
    find_by(token_digest: digest_token(raw)) if raw.present?
  end

  # At most one write a minute, however often the program calls.
  def touch_last_used!
    update_column(:last_used_at, Time.current) if last_used_at.nil? || last_used_at < 1.minute.ago
  rescue ActiveRecord::StatementTimeout
    # Only for the Users page: never fail a request because this write was locked out.
  end

  private

  def assign_token
    return if token_digest.present?

    self.raw_token = SecureRandom.hex(20)
    self.token_digest = self.class.digest_token(raw_token)
  end

  def reader_is_a_grown_up
    errors.add(:user, "cannot be a child") if user&.child?
  end
end
