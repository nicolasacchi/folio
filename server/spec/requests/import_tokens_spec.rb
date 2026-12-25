require "rails_helper"

RSpec.describe "Programs that send books", type: :request do
  let!(:admin) { create(:user, email_address: "serena@example.com", name: "Serena", admin: true) }

  def sign_in(user)
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  def create_token(name: "kb", user: admin)
    post import_tokens_path, params: { import_token: { name: name, user_id: user.id } }
  end

  def page = Nokogiri::HTML(response.body)

  context "as an admin" do
    before { sign_in(admin) }

    it "shows a new token once, in the answer to the form and nowhere else" do
      create_token

      expect(response).to have_http_status(:ok)
      raw = page.at_css(".token-box")["data-clipboard-text-value"]
      token = ImportToken.sole
      expect(ImportToken.authenticate(raw)).to eq(token)
      expect(token).to have_attributes(name: "kb", user: admin)
      expect(response.headers["Cache-Control"]).to include("no-store")
      expect(flash.to_h.to_s).not_to include(raw)

      get users_path

      expect(response.body).to include("<b>kb</b>").and include("for Serena").and include("never used")
      expect(response.body).not_to include(raw)
      expect(response.body).not_to include(token.token_digest)
    end

    it "offers the grown-ups as readers, never a child" do
      create(:user, email_address: "elmer@example.com", name: "Elmer")
      egon = create(:user, email_address: "egon@example.com", name: "Egon", child: true)

      get users_path
      expect(page.css("select[name='import_token[user_id]'] option").map(&:text)).to eq(%w[Elmer Serena])

      create_token(user: egon)
      expect(response).to redirect_to(users_path)
      expect(flash[:alert]).to include("cannot be a child")
      expect(ImportToken.count).to eq(0)
    end

    it "takes the tokens away from somebody who becomes a child" do
      elmer = create(:user, email_address: "elmer@example.com", name: "Elmer")
      raw = create(:import_token, user: elmer).raw_token
      own = create(:import_token, user: admin)

      patch user_path(elmer), params: { user: { child: "1" } }

      expect(elmer.reload).to be_child
      expect(ImportToken.all).to eq([ own ])
      get "/api/v1/library", headers: { "Authorization" => "Bearer #{raw}" }
      expect(response).to have_http_status(:unauthorized)
    end

    it "wants a name" do
      create_token(name: " ")

      expect(response).to redirect_to(users_path)
      expect(flash[:alert]).to include("Name")
    end

    it "revokes a token, and the books it sent stay" do
      token = create(:import_token, user: admin)
      book = create(:book, import_key: SecureRandom.uuid)

      delete import_token_path(token)

      expect(response).to redirect_to(users_path)
      expect(ImportToken.authenticate(token.raw_token)).to be_nil
      expect(Book.exists?(book.id)).to be(true)
    end
  end

  it "is for admins only" do
    token = create(:import_token, user: admin)
    sign_in(create(:user, email_address: "elmer@example.com", name: "Elmer"))

    expect { create_token }.not_to change(ImportToken, :count)
    expect(response).to redirect_to(root_path)

    delete import_token_path(token)
    expect(response).to redirect_to(root_path)
    expect(ImportToken.exists?(token.id)).to be(true)
  end
end
