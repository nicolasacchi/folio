# Rendering of ReadingHistory data: plain HTML/CSS and inline SVG, no
# chart library.
module ReadingHelper
  HEATMAP_CELL = 12
  HEATMAP_GAP = 3
  HEATMAP_WEEKS = 53

  # "1 h 20 min", "12 min", "under 1 min"; nil duration is unknown, never 0.
  def reading_duration(seconds)
    return "duration unknown" if seconds.nil?

    minutes = (seconds / 60.0).round
    return "under 1 min" if minutes < 1
    return "#{minutes} min" if minutes < 60

    hours, rest = minutes.divmod(60)
    rest.zero? ? "#{hours} h" : "#{hours} h #{rest} min"
  end

  def heatmap_level(samples)
    case samples.to_i
    when 0 then 0
    when 1 then 1
    when 2..3 then 2
    when 4..9 then 3
    else 4
    end
  end

  # GitHub-style year grid: one column per week (Monday first), one row per
  # weekday, ending on the week containing +today+.
  def reading_heatmap(days, today: ReadingSample.local_date(Time.current))
    step = HEATMAP_CELL + HEATMAP_GAP
    first_monday = today.beginning_of_week - (HEATMAP_WEEKS - 1).weeks
    width = HEATMAP_WEEKS * step + 24
    height = 7 * step + 16
    cells = []
    months = []
    HEATMAP_WEEKS.times do |week|
      monday = first_monday + week.weeks
      months << content_tag(:text, monday.strftime("%b"), x: 24 + week * step, y: 9, class: "heatmap-month") if monday.day <= 7
      7.times do |weekday|
        day = monday + weekday
        next if day > today

        entry = days.fetch(day, nil)
        cells << content_tag(:rect, content_tag(:title, heatmap_title(day, entry)),
          x: 24 + week * step, y: 14 + weekday * step, width: HEATMAP_CELL, height: HEATMAP_CELL,
          rx: 2, class: "heatmap-cell heatmap-cell--#{heatmap_level(entry && entry[:samples])}")
      end
    end
    labels = { 0 => "Mon", 2 => "Wed", 4 => "Fri" }.map { |row, text|
      content_tag(:text, text, x: 0, y: 14 + row * step + 10, class: "heatmap-month")
    }
    content_tag(:svg, safe_join(months + labels + cells),
      viewBox: "0 0 #{width} #{height}", width: width, height: height, class: "heatmap",
      role: "img", "aria-label": "Reading activity over the last year, one square per day")
  end

  def heatmap_title(day, entry)
    label = l(day, format: "%a %-d %b %Y")
    return "#{label}: no recorded activity" unless entry

    parts = [ pluralize(entry[:samples], "position update") ]
    parts << "about #{reading_duration(entry[:known_seconds])} in sessions with a known length" if entry[:known_seconds].positive?
    "#{label}: #{parts.join(", ")}"
  end

  # Progress-over-time curve: points are [Time, percent]. A single point is
  # drawn as a dot (no curve to speak of).
  def reading_sparkline(points, width: 260, height: 56)
    return nil if points.empty?

    pad = 4
    first = points.first[0].to_f
    span = points.last[0].to_f - first
    coords = points.map do |time, percent|
      x = span.zero? ? width / 2.0 : pad + (time.to_f - first) / span * (width - 2 * pad)
      y = height - pad - (percent.clamp(0, 100) / 100.0) * (height - 2 * pad)
      [ x.round(1), y.round(1) ]
    end
    shape = if coords.size == 1
      tag.circle(cx: coords[0][0], cy: coords[0][1], r: 3, class: "sparkline-dot")
    else
      tag.polyline(points: coords.map { |x, y| "#{x},#{y}" }.join(" "), class: "sparkline-line", fill: "none")
    end
    tag.svg(
      tag.line(x1: pad, y1: height - pad, x2: width - pad, y2: height - pad, class: "sparkline-axis") + shape,
      viewBox: "0 0 #{width} #{height}", class: "sparkline", role: "img",
      "aria-label": "Progress from #{points.first[1].round}% to #{points.last[1].round}% between " \
        "#{l(points.first[0].to_date)} and #{l(points.last[0].to_date)}"
    )
  end
end
