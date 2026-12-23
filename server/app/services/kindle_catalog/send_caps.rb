module KindleCatalog
  # What one Kindle may queue for itself: 30 new or re-armed sends a UTC day
  # (counted in Rails.cache) and 50 deliveries waiting at once. Both are
  # refusals the API answers with 429 and no Retry-After (a cap that resets at
  # midnight must not freeze the page that reads it).
  module SendCaps
    DAILY = 30
    PENDING = 50

    module_function

    def exhausted?(device)
      sent_today(device) >= DAILY
    end

    def queue_full?(device)
      device.deliveries.pending.count >= PENDING
    end

    # Takes one send of the day before the delivery is created. The counter
    # moves in one atomic increment (solid_cache locks the row), so requests
    # in flight together cannot all read the same count: the one that lands
    # past DAILY gives its place back and is refused. True when the place is
    # taken. With no working cache nothing is counted and nothing refused.
    def reserve!(device)
      return false if exhausted?(device)

      count = Rails.cache.increment(key(device), 1, expires_in: seconds_left + 1.hour.to_i)
      return true if count.nil? || count <= DAILY

      release!(device)
      false
    end

    # Gives a reserved place back: the send turned out to queue nothing.
    def release!(device)
      Rails.cache.decrement(key(device), 1, expires_in: seconds_left + 1.hour.to_i)
    end

    def sent_today(device)
      Rails.cache.read(key(device)).to_i
    end

    def key(device)
      "kindle_catalog/sends/#{device.id}/#{Time.now.utc.to_date.iso8601}"
    end

    def seconds_left
      now = Time.now.utc
      (now.end_of_day - now).ceil
    end
  end
end
