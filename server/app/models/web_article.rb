# A page of the web that a reader asked to have as a book, and how far that is
# (WebArticleJob). `url` is the address they gave, `final_url` where it led.
# `device` is the Kindle the book goes to, or nil for only the library. The row
# stays when it is done: it is how Folio knows a page it has a book of.
class WebArticle < ApplicationRecord
  STATUSES = %w[pending working done failed].freeze
  # The job takes some minutes at most. One that is still at work after this was
  # stopped, and one that still waits may have no job at all: asking again does
  # no harm, since the second job finds nothing left to do.
  STUCK_AFTER = 15.minutes

  FOREIGN_NAME = "Folio cannot go to a site with such letters in its name. Open the page and copy its address " \
                 "from the browser: there the name begins with xn--.".freeze

  belongs_to :user
  belongs_to :book, optional: true
  belongs_to :device, optional: true

  normalizes :url, with: ->(text) { address(text) || text }

  validates :status, inclusion: { in: STATUSES }
  validate :url_is_an_address

  scope :active, -> { where(status: %w[pending working]) }

  # The reader's own list follows it live. At once and not by a job, which would
  # wait in the very queue that this article's job holds.
  after_commit :refresh_list

  STATUSES.each do |name|
    define_method("#{name}?") { status == name }
  end

  # "Example.com/a page#part" => "https://example.com/a%20page"; nil for text
  # that is no web address.
  def self.address(text)
    text = text.to_s.strip
    text = "https://#{text}" if text.match?(/\A[\w-]+(\.[\w-]+)+([:\/?#]|\z)/)
    uri = Library::WebAddress.parse(text)
    return if uri.nil? || uri.userinfo || !uri.hostname.match?(/\A[\w.-]+\z|:/)

    uri.fragment = nil
    uri.normalize.to_s
  end

  # The reader's latest that became a book of the page at +url+, if the book is
  # still there.
  def self.made_from(url, user:)
    where(user: user, status: "done").where.not(book_id: nil).where("url = :url OR final_url = :url", url: url).order(:id).last
  end

  def can_try_again? = failed? || (!done? && updated_at < STUCK_AFTER.ago)

  def try_again!
    update!(status: "pending", error: nil, finished_at: nil, updated_at: Time.current)
    WebArticleJob.perform_later(id)
  end

  def start!
    update!(status: "working", error: nil)
  end

  def finish!
    update!(status: "done", finished_at: Time.current)
  end

  def fail!(message)
    update!(status: "failed", error: message, finished_at: Time.current)
  end

  private

  # A list that is not fresh does no harm; the article goes on.
  def refresh_list
    broadcast_refresh_to user, "web_articles"
  rescue ActiveRecord::ActiveRecordError => error
    Rails.logger.warn("[web_article] #{id}: the list was not refreshed: #{error.message}")
  end

  def url_is_an_address
    return if self.class.address(url)

    # The name of a site in other letters is written in plain ones underneath
    # (xn--...), and nothing here knows how.
    foreign = url.match?(%r{\A\s*(https?://)?[^/?#[:space:]]*[^[:ascii:]][^/?#[:space:]]*\.[^/?#[:space:]]+([/?#]|\z)}i)
    errors.add(:base, foreign ? FOREIGN_NAME : "That is not a web address.")
  end
end
