require "rails_helper"

RSpec.describe "From the web", type: :request do
  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let(:address) { "https://example.com/story" }

  before { sign_in(serena) }

  def sign_in(user) = post(session_path, params: { email_address: user.email_address, password: "password" })
  def page = Nokogiri::HTML(response.body)
  def ask(status: "done", user: serena, url: address, **more) = WebArticle.create!(user: user, url: url, status: status, **more)

  describe "the form" do
    it "is found under Upload and has the reader's usual Kindle chosen" do
      create(:device, name: "Another")
      serena.update!(preferred_device: create(:device, name: "Kitchen Kindle"))

      get new_upload_path
      get page.at_css("main a[href='#{new_web_article_path}']")["href"]

      expect(page.at_css("select option[selected]").text).to eq("Kitchen Kindle")
      expect(page.css("select option").map(&:text)).to eq([ "Only the library", "Another", "Kitchen Kindle" ])
    end

    it "begins with the address of a bookmark, or with the one in what a phone shares" do
      get new_web_article_path(url: address)
      expect(page.at_css("#url")["value"]).to eq(address)

      get new_web_article_path(text: "A good story #{address} from the paper")
      expect(page.at_css("#url")["value"]).to eq(address)
    end

    it "is what a phone's share menu opens" do
      get pwa_manifest_path(format: :json)

      target = response.parsed_body["share_target"]
      get target["action"], params: { target["params"]["url"] => address }
      expect(page.at_css("#url")["value"]).to eq(address)
    end
  end

  it "takes an address, with or without its https, for the chosen Kindle or only for the library" do
    kindle = create(:device)

    expect { post web_articles_path, params: { url: " Example.com/story#comments ", device_id: kindle.id } }
      .to have_enqueued_job(WebArticleJob)
    expect(WebArticle.last).to have_attributes(user: serena, url: address, device: kindle, status: "pending")
    expect(response).to redirect_to(web_articles_path)

    post web_articles_path, params: { url: "https://example.com/other", device_id: "" }
    expect(WebArticle.last).to have_attributes(url: "https://example.com/other", device: nil)
  end

  it "queues the work also when the list cannot be told" do
    allow(Turbo::StreamsChannel).to receive(:broadcast_refresh_to).and_call_original
    allow(Turbo::StreamsChannel).to receive(:broadcast_refresh_to).with(serena, "web_articles", any_args)
      .and_raise(ActiveRecord::StatementTimeout, "database is locked")

    expect { post web_articles_path, params: { url: address } }.to have_enqueued_job(WebArticleJob)
    expect(response).to redirect_to(web_articles_path)
  end

  it "refuses what is no web address and keeps it in the form" do
    [ "", "hello", "good morning, Egon", "ftp://example.com/a", "javascript:alert(1)", "https://", "file:///etc/passwd",
      "https://user:secret@example.com/" ].each do |nonsense|
      expect { post web_articles_path, params: { url: nonsense } }.not_to have_enqueued_job

      expect(response).to have_http_status(:unprocessable_content)
      expect(response.body).to include("That is not a web address.")
      expect(page.at_css("#url")["value"]).to eq(nonsense)
    end
    expect(WebArticle.count).to eq(0)
  end

  it "says what to do about a site with other letters in its name" do
    [ "https://münchen.example/bier", "caffè.example" ].each do |url|
      post web_articles_path, params: { url: url }
      expect(page.at_css(".flash--alert").text).to include("copy its address from the browser")
    end

    post web_articles_path, params: { url: "https://xn--mnchen-3ya.example/größe" }
    expect(WebArticle.sole.url).to eq("https://xn--mnchen-3ya.example/gr%C3%B6%C3%9Fe")
  end

  describe "the same address again" do
    let(:book) { create(:book, title: "A Week at the Lighthouse") }

    it "leads to the book there is already" do
      ask(url: "https://example.com/short", final_url: address, book: book)

      [ address, "https://example.com/short" ].each do |url|
        expect { post web_articles_path, params: { url: url } }.not_to have_enqueued_job
        expect(page.at_css(".flash a[href='#{book_path(book)}']").text).to eq("A Week at the Lighthouse")
      end
      expect(WebArticle.count).to eq(1)
    end

    it "waits for the one that is on its way" do
      ask(status: "pending")

      expect { post web_articles_path, params: { url: address } }.not_to have_enqueued_job
      expect(response).to redirect_to(web_articles_path)
      expect(WebArticle.count).to eq(1)
    end

    it "starts afresh after a failure, after the book was deleted, and for another reader" do
      ask(status: "failed", error: "The site took too long to answer.")
      expect { post web_articles_path, params: { url: address } }.to have_enqueued_job(WebArticleJob)
      expect(WebArticle.sole).to be_pending

      WebArticle.sole.update!(status: "done", book: book)
      book.destroy!
      expect { post web_articles_path, params: { url: address } }.to have_enqueued_job(WebArticleJob)

      WebArticle.sole.update!(status: "done", book: create(:book), user: create(:user, email_address: "elmer@example.com"))
      expect { post web_articles_path, params: { url: address } }.to have_enqueued_job(WebArticleJob)
    end
  end

  describe "the list" do
    it "shows a reader their own pages: the book, or why there is none" do
      book = create(:book, title: "A Week at the Lighthouse")
      ask(book: book, site: "The Coast Letter")
      ask(status: "failed", url: "https://example.com/gone", error: "The site has no page at that address (404).")
      ask(user: create(:user, email_address: "elmer@example.com"), url: "https://example.com/of-elmer")

      get web_articles_path

      expect(page.at_css("main a[href='#{book_path(book)}']").text).to eq("A Week at the Lighthouse")
      expect(page.at_css("main").text).to include("The Coast Letter", "The site has no page at that address (404).")
      expect(page.css("form[action$='try_again']").size).to eq(1)
      expect(response.body).not_to include("of-elmer")
    end

    it "follows a page live" do
      web_article = ask(status: "pending")
      get web_articles_path

      stream = Turbo::StreamsChannel.verified_stream_name(page.at_css("turbo-cable-stream-source")["signed-stream-name"])
      expect { web_article.start! }
        .to(have_broadcasted_to(stream).with { |message| expect(message).to include("refresh") })
    end
  end

  describe "trying again" do
    it "is for a page that failed, or that was left halfway" do
      failed = ask(status: "failed", error: "The site took too long to answer.")
      expect { post try_again_web_article_path(failed) }.to have_enqueued_job(WebArticleJob).with(failed.id)
      expect(failed.reload).to have_attributes(status: "pending", error: nil)

      working = ask(status: "working", url: "https://example.com/other")
      expect { post try_again_web_article_path(working) }.not_to have_enqueued_job
      working.update_columns(updated_at: 1.hour.ago)
      expect { post try_again_web_article_path(working) }.to have_enqueued_job(WebArticleJob).with(working.id)
    end

    it "is also for one that waits for a job that never came" do
      waiting = ask(status: "pending")
      expect { post try_again_web_article_path(waiting) }.not_to have_enqueued_job

      waiting.update_columns(updated_at: 1.hour.ago)
      get web_articles_path
      expect(page.css("form[action='#{try_again_web_article_path(waiting)}']").size).to eq(1)
      expect { post try_again_web_article_path(waiting) }.to have_enqueued_job(WebArticleJob).with(waiting.id)
    end

    it "is not for the page of another reader" do
      of_elmer = ask(status: "failed", user: create(:user, email_address: "elmer@example.com"))

      expect { post try_again_web_article_path(of_elmer) }.not_to have_enqueued_job
      expect(response).to have_http_status(:not_found)
    end
  end

  it "is not for a child's profile" do
    failed = ask(status: "failed")
    egon = create(:user, email_address: "egon@example.com", name: "Egon", child: true)
    failed.update!(user: egon)
    patch session_path(user_id: egon.id)

    expect {
      [ -> { get web_articles_path }, -> { get new_web_article_path }, -> { post web_articles_path, params: { url: address } },
        -> { post try_again_web_article_path(failed) } ].each do |request|
        request.call
        expect(response).to redirect_to(root_path)
      end
    }.not_to have_enqueued_job
    get new_upload_path
    expect(response.body).not_to include(new_web_article_path)
  end
end
