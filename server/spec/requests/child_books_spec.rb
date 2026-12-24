require "rails_helper"

# How a parent looks after a child's catalog on the website: on a book's page,
# for a whole author or series, and through ?child= on the library page.
RSpec.describe "A child's catalog on the website", type: :request do
  include ActiveSupport::Testing::TimeHelpers

  let!(:nicola) { create(:user, email_address: "nik@example.com", name: "Nicola") }
  let!(:egon) { create(:user, email_address: "egon@example.com", name: "Egon", child: true) }

  before { post session_path, params: { email_address: nicola.email_address, password: "password" } }

  def page = Nokogiri::HTML(response.body)

  def seen = ChildCatalog.books(egon.reload)

  # The form of a button, by its text.
  def button(text) = page.css("form.button_to").find { |form| form.text.squish == text }

  def press(text)
    form = button(text)
    verb = form.at_css("input[name=_method]")&.[]("value") || "post"
    public_send(verb, form["action"])
  end

  describe "on a book's page" do
    def standing
      get book_path(book)
      page.at_css(".child-standings .action-row span").text.squish
    end

    context "with a book of the children's shelf" do
      let!(:book) { create(:book, title: "Harbour Lights", category: "fiction/kids_ya") }

      it "hides it, and undo gives it back" do
        expect(standing).to eq("Egon: in the catalog (Fiction / Ragazzi e YA)")

        press("Hide from Egon")
        expect(seen).to eq([])
        expect(standing).to eq("Egon: hidden by you")

        press("Undo")
        expect(seen).to eq([ book ])
        expect(standing).to eq("Egon: in the catalog (Fiction / Ragazzi e YA)")
      end
    end

    context "with any other book" do
      let!(:book) { create(:book, title: "Saltwater Catechism") }

      it "shows it, and undo takes it out again" do
        expect(standing).to eq("Egon: not in the catalog")

        press("Show to Egon")
        expect(seen).to eq([ book ])
        expect(standing).to eq("Egon: added by you")

        press("Undo")
        expect(seen).to eq([])
      end

      it "says when it is there because it was sent to the child" do
        create(:delivery, book: book, device: create(:device), owner: egon)

        expect(standing).to eq("Egon: in the catalog (sent to them)")
        expect(button("Hide from Egon")).to be_present
      end

      it "says nothing about children where there are none" do
        egon.destroy!

        get book_path(book)

        expect(page.at_css(".child-standings")).to be_nil
      end
    end
  end

  describe "a whole author or series" do
    let!(:tide) { (1..3).map { |n| create(:book, title: "Tide #{n}", author: "Ilse Varga", series: "Tidewater", series_index: n) } }
    let!(:other) { create(:book, title: "Cinder Law", author: "Ilse Varga") }

    it "is shown to the child in one go, a book hidden before too" do
      ChildBook.create!(user: egon, book: tide[0], allowed: false)
      get root_path(author: "Ilse Varga")

      press("Show all 4 to Egon")

      expect(response).to redirect_to(root_path)
      expect(flash[:notice]).to eq("Egon now sees 4 books.")
      expect(seen).to contain_exactly(*tide, other)
      get root_path(author: "Ilse Varga")
      expect(button("Show all 4 to Egon")).to be_nil
      expect(page.at_css(".child-offer").text).to include("Egon sees them all")
    end

    it "takes a series alone" do
      get root_path(series: "Tidewater")

      press("Show all 3 to Egon")

      expect(seen).to match_array(tide)
    end

    it "is only offered for the whole of it: not under another filter, nor for the whole library" do
      [ {}, { author: "Ilse Varga", series: "Tidewater" }, { author: "Ilse Varga", category: "uncategorized" },
        { author: "Ilse Varga", child: egon.id } ].each do |filter|
        get root_path(filter)

        expect(page.at_css(".child-offer")).to be_nil, filter.inspect
      end
    end

    it "moves what the Kindle's probe follows, so it hears of it" do
      device = create(:device)
      before = device.queue_version

      travel_to(5.minutes.from_now) { post child_books_path(user_id: egon.id, author: "Ilse Varga", allowed: true) }

      expect(device.queue_version).to be > before
    end
  end

  it "takes marks for children only, and needs to be told which way" do
    book = create(:book)

    post child_books_path(user_id: nicola.id, book_id: book.id, allowed: true)
    expect(response).to have_http_status(:not_found)

    post child_books_path(user_id: egon.id, book_id: book.id)
    expect(response).to have_http_status(:bad_request)

    post child_books_path(user_id: egon.id, allowed: true)
    expect(response).to have_http_status(:bad_request)
    expect(ChildBook.count).to eq(0)
  end

  it "asks somebody who is not signed in to sign in" do
    delete session_path

    post child_books_path(user_id: egon.id, book_id: create(:book).id, allowed: true)

    expect(response).to redirect_to(new_session_path)
    expect(ChildBook.count).to eq(0)
  end

  describe "?child=" do
    before do
      create(:book, title: "Harbour Lights", category: "fiction/kids_ya")
      create(:book, title: "Harbour Murders", category: "fiction/crime")
    end

    it "lists what the child finds, and keeps to it when the order changes" do
      get root_path(child: egon.id)

      expect(response.body).to include("Harbour Lights")
      expect(response.body).not_to include("Harbour Murders")
      expect(page.at_css(".chips").text.squish).to eq("child: Egon ✕")
      expect(page.at_css(".toolbar-form input[name=child]")["value"]).to eq(egon.id.to_s)
    end

    it "is the whole library for somebody who is not a child" do
      get root_path(child: nicola.id)

      expect(response.body).to include("Harbour Lights", "Harbour Murders")
    end
  end
end
