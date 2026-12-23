# Web-side queue management: "Send to Kindle" buttons on the book page, and
# whose book it is on that Kindle (the reader who sends it, until reassigned).
class DeliveriesController < ApplicationController
  def create
    book = Book.find(params[:book_id])
    device = resolve_device
    unless device
      return redirect_back fallback_location: book_path(book),
        alert: "No Kindle selected. Pick a device or set a preferred Kindle on the Devices page."
    end

    result = Deliveries::Request.call(book: book, device: device, variant: requested_variant, via: "web",
                                      reader: Current.user)
    case result.outcome
    when :external
      return redirect_back fallback_location: book_path(book),
        alert: "Not queued: this is an external book and Folio holds no file for it."
    when :drm_blocked
      return redirect_back fallback_location: book_path(book),
        alert: "Not queued: this book's file is DRM-protected, and Folio does not deliver protected files."
    end

    redirect_back fallback_location: book_path(book),
      notice: delivery_notice(book, device, result.delivery, result.queued?, result.variant_switched)
  end

  # Gives the book on that Kindle to a reader, or to everyone (a blank
  # user_id: shared).
  def update
    delivery = Delivery.find(params[:id])
    owner = params[:user_id].present? ? User.find(params[:user_id]) : nil
    delivery.give_to!(owner)
    redirect_back fallback_location: book_path(delivery.book),
      notice: "#{delivery.book.title} on #{delivery.device.name} is #{owner ? "#{owner.name}'s" : "everyone's"} now.",
      status: :see_other
  end

  def destroy
    delivery = Delivery.find(params[:id])
    delivery.destroy!
    redirect_back fallback_location: book_path(delivery.book),
      notice: "Removed from #{delivery.device.name}.", status: :see_other
  end

  private

  # params[:variant] (one of Delivery::VARIANTS) wins when present; else
  # the legacy ?raw=1/0 the "original"/"text layer" toggle used before
  # variants existed maps onto "original"/"auto". nil means "leave this
  # delivery's variant alone" (see the caller).
  def requested_variant
    return params[:variant] if Delivery::VARIANTS.include?(params[:variant].to_s)
    return nil unless params[:raw].present?

    ActiveModel::Type::Boolean.new.cast(params[:raw]) ? "original" : "auto"
  end

  # Names the variant whenever there's actually one worth naming (see
  # BookFile#delivery_path): "text" always is (it's a distinct feature);
  # "original" vs "auto" ("text layer") only differ from each other once
  # the book actually has a fresh OCR companion to bypass — with no
  # companion, every variant delivers the same file, so books with no OCR
  # companion keep the plain "Queued"/"Already queued" wording this
  # always had.
  def delivery_notice(book, device, delivery, queued, variant_switched)
    ocr_original = book.kindle_file&.ocr_fresh?
    variant = delivery.variant
    labeled = variant == "text" || ocr_original

    if variant_switched && labeled
      "Switched #{device.name} to the #{variant_label(variant, switched: true)} — it will re-deliver."
    elsif queued
      labeled ? "Queued for #{device.name} (#{variant_label(variant, switched: false)})." : "Queued for #{device.name}."
    else
      "Already queued for #{device.name}."
    end
  end

  def variant_label(variant, switched:)
    case variant
    when "text" then switched ? "text-only version" : "text only"
    when "original" then "original scan"
    else "text layer"
    end
  end

  def resolve_device
    if params[:device_id].present?
      Device.physical.find_by(id: params[:device_id])
    else
      Current.user.preferred_kindle
    end
  end
end
