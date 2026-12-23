module KindleCatalog
  # What a book is to one device, in the vocabulary the Kindle draws:
  #
  #   unsendable (reason external)  an entry with no file Folio holds
  #   removing                      an active delivery with a removal requested
  #   on_device                     an active, delivered delivery
  #   unsendable (reason drm)       nothing can be sent because of DRM
  #   converting                    queued, no Kindle file, a conversion running
  #                                 (or about to start)
  #   failed                        queued, no Kindle file, nothing running
  #   preparing                     queued, a Kindle file, still held back
  #   ready                         queued and listed by the device manifest
  #   unsendable (reason no_source) no delivery, no file, nothing to convert from
  #   none                          not on the device
  #
  # The flags tell kindled which button the server allows, so it never derives
  # them. Nothing here reads a file's bytes: a protected book is only named.
  class BookStatus
    KINDLE_TARGETS = %w[mobi azw3].freeze
    ACTIVE_CONVERSION = %w[pending running].freeze
    # A delivery (re)queued less than this ago whose conversion job has not
    # yet written a row is a conversion about to start, not a failure.
    CONVERSION_START_GRACE = 2.minutes

    Result = Struct.new(:state, :reason, :since, :needs_conversion, :can_send, :can_retry, :can_remove, :can_keep,
                        keyword_init: true) do
      def unsendable? = state == "unsendable"

      # The row state of a list: queued covers everything on its way.
      def list_state
        %w[converting preparing ready].include?(state) ? "queued" : state
      end

      def to_delivery
        { state: state, reason: reason, since: since, needs_conversion: needs_conversion,
          can_send: can_send, can_retry: can_retry, can_remove: can_remove, can_keep: can_keep }
      end
    end

    UNSET = Object.new.freeze

    # delivery: this device's active delivery of the book, when the caller has
    # already loaded it (a list loads them in one query); nil means none.
    def self.for(book, device, delivery: UNSET)
      delivery = device.deliveries.active.find_by(book_id: book.id) if delivery.equal?(UNSET)
      new(book, device, delivery).call
    end

    def initialize(book, device, delivery)
      @book = book
      @device = device
      @delivery = delivery
    end

    def call
      return unsendable("external") if @book.external_entry?

      if @delivery&.evict_requested?
        build("removing", since: @delivery.evict_requested_at, can_keep: true)
      elsif @delivery&.delivered?
        build("on_device", since: @delivery.delivered_at, can_remove: !@device.keeps_books?)
      elsif @book.kindle_blocked_by_drm?
        unsendable("drm")
      elsif @delivery
        pending
      else
        idle
      end
    end

    private

    def pending
      file = @book.kindle_file
      return build(held_back?(file) ? "preparing" : "ready", since: @delivery.updated_at) if file

      if converting?
        build("converting", since: conversion_since)
      else
        retry_target = retryable?
        build("failed", since: @delivery.updated_at, can_retry: retry_target)
      end
    end

    def idle
      return build("none", can_send: true) if @book.kindle_file

      target = @book.kindle_conversion_target
      return unsendable("no_source") unless target && @book.conversion_source_for(target)

      build("none", needs_conversion: true, can_send: true)
    end

    def held_back?(file)
      @delivery.held_back_for_preparation?(file)
    end

    def kindle_conversions
      @book.conversions.select { |conversion| KINDLE_TARGETS.include?(conversion.target_format) }
    end

    def converting?
      rows = kindle_conversions
      return true if rows.any? { |conversion| ACTIVE_CONVERSION.include?(conversion.status) }

      # Older rows (the failed one that made this a retry) do not count: only
      # a row made since the delivery was queued or retried shows the job ran.
      queued_at = @delivery.updated_at
      queued_at > CONVERSION_START_GRACE.ago && rows.none? { |conversion| conversion.created_at >= queued_at }
    end

    def conversion_since
      active = kindle_conversions.select { |conversion| ACTIVE_CONVERSION.include?(conversion.status) }
      (active.map(&:created_at).min || @delivery.updated_at)
    end

    # A retry can work when a conversion source exists and Calibre has not
    # refused it for good.
    def retryable?
      target = @book.kindle_conversion_target
      source = target && @book.conversion_source_for(target)
      source.present? && !Conversion.refused_for_good?(source, target)
    end

    def unsendable(reason)
      build("unsendable", reason: reason)
    end

    def build(state, since: nil, reason: nil, needs_conversion: false, can_send: false, can_retry: false,
              can_remove: false, can_keep: false)
      Result.new(state: state, reason: reason, since: since&.to_i, needs_conversion: needs_conversion,
                 can_send: can_send, can_retry: can_retry, can_remove: can_remove, can_keep: can_keep)
    end
  end
end
