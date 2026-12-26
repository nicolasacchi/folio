class DevicesController < ApplicationController
  RECENT_READING = 8

  before_action :set_device, only: [ :show, :update, :evict_suggested, :destroy, :prefer, :regenerate_token,
                                     :give_shared ]

  def index
    @devices = Device.physical.includes(:main_user).order(:name)
    @device = Device.new
    @preferred_device_id = Current.user.preferred_device_id
    @default_kindle = Current.user.default_kindle
  end

  def show
    @on_device = @device.deliveries.on_device.includes(:owner, book: :book_files)
      .sort_by { |d| d.book.title.to_s.downcase }
    @queued = @device.deliveries.pending.includes(:owner, book: :book_files).order(created_at: :asc)
    @removing = @device.deliveries.evict_requested.includes(:book, :owner).order(evict_requested_at: :desc)
    @shared_count = @device.deliveries.active.shared.count
    @removed = @device.deliveries.removed.includes(:book).order(removed_at: :desc).limit(10)
    @syncs = @device.device_syncs.recent.limit(15)
    # Skipped entries carry a public id; show the title when we know it.
    skipped_ids = @syncs.flat_map { |sync| Array(sync.skipped).filter_map { |entry| entry["id"] if entry.respond_to?(:key?) } }.uniq
    @skipped_titles = Book.where(public_id: skipped_ids).pluck(:public_id, :title).to_h
    # One line per book: its newest state here, whoever's it is. A book has
    # at most one state per reader and one of nobody's, which bounds the rows
    # RECENT_READING books can take.
    @reading = @device.reading_states.includes(:book, :user).order(content_mtime: :desc)
      .limit(RECENT_READING * (readers.size + 1)).to_a.uniq(&:book_id).first(RECENT_READING)
    # Every reader's state of each book on the device, newest first.
    @reading_by_book = @device.reading_states.includes(:user).order(content_mtime: :desc).group_by(&:book_id)
    @planner = Library::EvictionPlanner.new(@device)
    @plan = @planner.plan
    @on_device_bytes = @on_device.sum { |d| d.book.kindle_file&.size.to_i }
    @annotation_count = @device.annotations.count
  end

  def create
    device = Device.new(device_params)
    if device.save
      redirect_to devices_path, notice: "Device added. Token: #{device.raw_token}"
    else
      redirect_to devices_path, alert: device.errors.full_messages.to_sentence
    end
  end

  def update
    if @device.update(device_settings_params)
      redirect_to device_path(@device), notice: "Device settings saved."
    else
      redirect_to device_path(@device), alert: @device.errors.full_messages.to_sentence
    end
  end

  # One tap applies every suggestion in the current eviction plan.
  def evict_suggested
    if @device.keeps_books?
      return redirect_to device_path(@device), alert: helpers.keeps_books_notice(@device)
    end

    plan = @device.eviction_plan
    plan.each { |suggestion| suggestion.delivery.request_eviction!(suggestion.reason) }
    redirect_to device_path(@device),
      notice: plan.any? ? "#{plan.size} #{"removal".pluralize(plan.size)} queued for next sync." : "Nothing to remove."
  end

  # Writes only Current.user.preferred_device_id — never another user's.
  def prefer
    Current.user.update!(preferred_device: @device)
    redirect_back fallback_location: devices_path, notice: "#{@device.name} is now your preferred Kindle."
  end

  # Every book on this Kindle that is nobody's (all of them, on a Kindle from
  # before reader profiles) becomes one reader's, with the reading the Kindle
  # recorded for it.
  def give_shared
    reader = User.find(params[:user_id])
    given = @device.deliveries.active.shared.to_a.each { |delivery| delivery.give_to!(reader) }
    notice = if given.any?
      "#{given.size} #{"book".pluralize(given.size)} on #{@device.name} now #{given.one? ? "belongs" : "belong"} to #{reader.name}."
    else
      "No shared books on #{@device.name}."
    end
    redirect_to device_path(@device), notice: notice
  end

  # The old token stops working at once; the new one is shown exactly once, like
  # at creation (only its digest is stored). The history stays: today the
  # only other way to revoke a token is to delete the device.
  def regenerate_token
    @device.regenerate_token!
    redirect_to device_path(@device),
      notice: "New token for #{@device.name}: #{@device.raw_token}. The old one no longer works. Put the new one in kindled's config."
  end

  def destroy
    @device.destroy!
    redirect_to devices_path, notice: "Device removed.", status: :see_other
  end

  private

  # .physical excludes the synthetic "Folio Web" device (Device.web_reader!)
  # so it 404s here instead of exposing a working destroy/settings UI for it
  # — deleting it would cascade-destroy every web annotation and Kindle
  # write-back sync row for the household (see Device#annotations/
  # #reading_states dependent: :destroy).
  def set_device
    @device = Device.physical.find(params[:id])
  end

  def device_params
    params.expect(device: [ :name ])
  end

  def device_settings_params
    permitted = params.expect(device: [ :name, :low_space_threshold_mb, :auto_evict,
                                        :modern_reader_pinned, :freeze_experiments, :reader_writeback, :paused,
                                        :main_user_id, :catalog_enabled, :catalog_notes, :reader_profiles, :leave_code ])
    permitted[:main_user_id] = nil if permitted[:main_user_id].blank?
    permitted
  end
end
