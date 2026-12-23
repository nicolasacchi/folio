class ApplicationController < ActionController::Base
  include Authentication
  # Only allow modern browsers supporting webp images, web push, badges, import maps, CSS nesting, and CSS :has.
  allow_browser versions: :modern

  # Changes to the importmap will invalidate the etag for HTML responses
  stale_when_importmap_changes

  helper_method :readers, :reader_profiles?, :children

  private

  def require_admin!
    redirect_to root_path, alert: "Admins only." unless Current.user&.admin?
  end

  # Everyone who reads here, by name: the profiles of the header menu and the
  # people a book on a Kindle can belong to.
  def readers
    @readers ||= User.by_name.to_a
  end

  # Whose-book-is-it only means something with somebody to tell apart.
  def reader_profiles?
    readers.many?
  end

  # The readers whose Kindle shows only the books of ChildCatalog, by name.
  def children
    readers.select(&:child?)
  end
end
