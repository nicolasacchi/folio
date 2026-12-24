require 'rails_helper'

RSpec.describe "Sessions", type: :request do
  include ActiveSupport::Testing::TimeHelpers

  let!(:user) { create(:user, email_address: "reader@example.com") }

  def sign_in
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  it "stays authenticated within the session's max age" do
    sign_in
    travel_to(Authentication::SESSION_MAX_AGE.from_now - 1.day) do
      get root_path
      expect(response).not_to redirect_to(new_session_path)
    end
  end

  it "rejects and destroys a session older than the absolute max age" do
    sign_in
    expect(Session.count).to eq(1)

    travel_to(Authentication::SESSION_MAX_AGE.from_now + 1.day) do
      get root_path
      expect(response).to redirect_to(new_session_path)
    end

    expect(Session.count).to eq(0)
  end

  it "behaves like an unauthenticated request once expired, not an error" do
    sign_in

    travel_to(Authentication::SESSION_MAX_AGE.from_now + 1.day) do
      get root_path
      follow_redirect!
      expect(response).to have_http_status(:ok)
    end
  end

  it "a child cannot sign in, and is told what a wrong password is told" do
    user.update!(child: true)

    sign_in

    expect(Session.count).to eq(0)
    expect(response).to redirect_to(new_session_path)
    expect(flash[:alert]).to eq("Try another email address or password.")
    get root_path
    expect(response).to redirect_to(new_session_path)
  end

  describe "reader profiles" do
    let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }

    before { user.update!(name: "Nicola") }

    it "shows who is reading and offers every other reader, in the header" do
      sign_in

      get queue_path

      expect(response.body).to include(%(<span class="reader-menu-name">Nicola</span>))
      expect(response.body).to include(%(action="#{session_path(user_id: serena.id)}"))
      expect(response.body).not_to include(%(action="#{session_path(user_id: user.id)}"))
      expect(response.body).to include("Sign out")
    end

    it "switches the session to another reader with no password, and returns to the page" do
      sign_in
      session_row = Session.last

      patch session_path(user_id: serena.id), headers: { "Referer" => queue_url }

      expect(response).to redirect_to(queue_url)
      expect(session_row.reload.user).to eq(serena)
      expect(Session.count).to eq(1)
      follow_redirect!
      expect(response.body).to include(%(<span class="reader-menu-name">Serena</span>))
      expect(response.body).to include("Reading as Serena.")
    end

    it "keeps the session's age: switching does not extend it" do
      sign_in
      created = Session.last.created_at

      travel_to(1.day.from_now) { patch session_path(user_id: serena.id) }

      expect(Session.last.created_at).to eq(created)
    end

    it "sends what the reader does next to the new reader" do
      sign_in
      device = create(:device)
      book = create(:book)

      patch session_path(user_id: serena.id)
      post deliveries_path, params: { book_id: book.id, device_id: device.id }

      expect(Delivery.last.owner).to eq(serena)
    end

    it "lets a grown-up read as a child, and back" do
      serena.update!(child: true)
      sign_in

      patch session_path(user_id: serena.id)
      get queue_path
      expect(response.body).to include(%(<span class="reader-menu-name">Serena</span>))

      patch session_path(user_id: user.id)
      expect(Session.last.user).to eq(user)
    end

    it "is not offered to somebody who is not signed in" do
      patch session_path(user_id: serena.id)

      expect(response).to redirect_to(new_session_path)
      expect(Session.count).to eq(0)
    end

    it "answers 404 for a reader that does not exist, and stays who it was" do
      sign_in

      patch session_path(user_id: 0)

      expect(response).to have_http_status(:not_found)
      expect(Session.last.user).to eq(user)
    end
  end
end
