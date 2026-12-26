module DevicesHelper
  # Why a book cannot be removed from this Kindle by Folio, and what can be
  # done about it (see Device#keeps_books?).
  def keeps_books_notice(device)
    "#{device.name} does not let Folio delete books: REMOVALS is off in kindled's config. " \
      "Delete the book on the Kindle itself, or set REMOVALS=1 there."
  end

  # Explains an eviction reason token produced by Library::EvictionPlanner
  # (see its criteria comment for the source of truth) as a tooltip for the
  # device and queue pages. Reasons the planner didn't produce itself
  # ("requested from web", "missing on device") aren't tied to a fixed
  # threshold, so they get no hint.
  def eviction_reason_hint(reason)
    case reason.to_s.delete_prefix("auto: ")
    when "finished"
      "Reading progress is above #{Book::READING_FINISHED_THRESHOLD}%."
    when "never opened"
      "Delivered more than #{Library::EvictionPlanner::NEVER_OPENED_AFTER.inspect} ago and still never opened."
    when /\Adormant \d+ days?\z/
      "Last opened more than #{Library::EvictionPlanner::DORMANT_AFTER.inspect} ago."
    when "expired"
      "Sent for a number of days only: they are over, and nobody made a note in it."
    end
  end

  # When a book leaves this Kindle by itself, for one that does: see
  # Deliveries::Expiry. Once its last day has passed it goes at the next sync.
  def expiry_note(delivery)
    return unless delivery.expires_on && delivery.device.lets_books_expire? && !delivery.noted?
    return "Stays while somebody is reading it." if delivery.days_over? && Deliveries::Expiry.being_read?(delivery.book_id)

    day = delivery.days_over? ? "soon" : "after #{l(delivery.expires_on, format: "%-d %B")}"
    "Leaves this Kindle #{day}, unless somebody makes a note in it."
  end

  # Renders an eviction reason with its hint as a title attribute, when one
  # applies — used anywhere a reason/evict_reason string is shown verbatim.
  def eviction_reason_span(reason, css_class: nil)
    hint = eviction_reason_hint(reason)
    content_tag(:span, reason, class: css_class, title: hint)
  end
end
