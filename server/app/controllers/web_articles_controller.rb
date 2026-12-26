# "From the web": an address becomes a book, and goes to a Kindle if one is
# chosen. The work is WebArticleJob's; the list shows a reader their own pages
# and how far each is.
class WebArticlesController < ApplicationController
  RECENT = 50

  before_action :refuse_child!

  def index
    @web_articles = mine.includes(:book, :device).order(created_at: :desc, id: :desc).limit(RECENT)
  end

  # url: the address to begin with, from a bookmark or from the share menu of a
  # phone (see the web app manifest). Some apps share it inside a text.
  def new
    @address = params[:url].presence || params[:text].to_s[%r{https?://\S+}]
    @device_id = Current.user.default_kindle&.id
    load_devices
  end

  def create
    web_article = mine.new(url: params[:url].to_s, device: chosen_device)
    unless web_article.valid?
      flash.now[:alert] = web_article.errors.full_messages.to_sentence
      return ask_again
    end
    if (@already = WebArticle.made_from(web_article.url, user: Current.user))
      return ask_again
    end
    if mine.active.exists?(url: web_article.url)
      return redirect_to web_articles_path, notice: "That page is already on its way."
    end

    # An earlier try of the same page has nothing more to say.
    mine.where(url: web_article.url).destroy_all
    web_article.save!
    WebArticleJob.perform_later(web_article.id)
    redirect_to web_articles_path, notice: "Folio is getting the page. The book appears here when it is ready."
  end

  def try_again
    web_article = mine.find(params[:id])
    return redirect_to web_articles_path, alert: "Nothing to try again there." unless web_article.can_try_again?

    web_article.try_again!
    redirect_to web_articles_path, notice: "Folio tries that page again.", status: :see_other
  end

  private

  def mine = WebArticle.where(user: Current.user)

  def refuse_child!
    redirect_to root_path, alert: "Not while reading as a child." if Current.user.child?
  end

  def chosen_device
    Device.physical.find(params[:device_id]) if params[:device_id].present?
  end

  def ask_again
    @address = params[:url]
    @device_id = params[:device_id].presence&.to_i
    load_devices
    render :new, status: :unprocessable_content
  end

  def load_devices
    @devices = Device.physical.order(:name)
  end
end
