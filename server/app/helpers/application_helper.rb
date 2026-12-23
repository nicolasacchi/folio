module ApplicationHelper
  # "· Serena's" after a book on a Kindle that belongs to a reader; nothing
  # for a shared book, or where there is only one reader to begin with.
  def owner_note(delivery)
    return unless reader_profiles? && delivery.owner

    tag.span("· #{delivery.owner.name}'s", class: "muted")
  end

  # Whose a Kindle reading state (a bookmark) or an annotation is, by name;
  # nil for nobody's, or where there is only one reader to begin with.
  def reader_name(record)
    record.user.name if reader_profiles? && record.user
  end

  # The page being shown, with another query string: how the pager, the
  # filter chips and the filter shortcuts link back to it. The path is the
  # current route's own and the parameters only ever become a query string.
  # Never url_for(request.query_parameters...): handed raw parameters it
  # reads `host`, `protocol` and the like as its own options, so
  # /?host=evil.example would point every such link at that host.
  def current_path_with(query)
    path = url_for(only_path: true)
    query.empty? ? path : "#{path}?#{query.to_query}"
  end

  # Annotation#location_label renders e.g. "page 12 · loc. 340–355" — "loc."
  # (a Kindle location, not a page number) is cryptic on its own, so wrap it
  # in an <abbr> the first time it'd otherwise be plain text.
  def location_label_html(annotation)
    label = annotation.location_label
    return nil if label.blank?

    safe_join(label.split(/(loc\.)/).map { |part|
      part == "loc." ? content_tag(:abbr, part, title: "Kindle location, not a page number") : part
    })
  end
end
