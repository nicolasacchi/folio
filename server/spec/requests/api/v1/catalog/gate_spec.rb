require "rails_helper"

# Who may use the catalog at all: a device with the switch on, that is a
# physical Kindle, holding a valid token. Every route, in the order token,
# then switch, then the route's own business.
RSpec.describe "Kindle catalog gate", type: :request do
  let!(:book) { create(:book) }
  let!(:device) { create(:device) } # switch off by default
  let(:headers) { { "X-Api-Token" => device.raw_token } }

  def routes
    id = book.public_id
    [
      [ :get, "/api/v1/catalog/screen" ],
      [ :get, "/api/v1/catalog/books/#{id}/cover" ],
      [ :post, "/api/v1/catalog/books/#{id}/delivery" ],
      [ :post, "/api/v1/catalog/books/#{id}/eviction" ],
      [ :post, "/api/v1/catalog/books/#{id}/eviction/cancel" ],
      [ :post, "/api/v1/catalog/books/#{id}/reader" ]
    ]
  end

  it "is off for a new device" do
    expect(device.catalog_enabled).to be(false)
    expect(device.catalog_notes).to be(false)
  end

  it "answers 404 catalog_off on every route while the device's switch is off" do
    routes.each do |verb, path|
      public_send(verb, path, headers: headers)

      expect(response).to have_http_status(:not_found), "#{verb} #{path}"
      expect(response.parsed_body).to eq("ok" => false, "error" => "catalog_off")
    end
  end

  it "answers 401 on every route without a token, and with a wrong one" do
    routes.each do |verb, path|
      public_send(verb, path)
      expect(response).to have_http_status(:unauthorized)
      expect(response.parsed_body).to eq("error" => "unauthorized")

      public_send(verb, path, headers: { "X-Api-Token" => "nope" })
      expect(response).to have_http_status(:unauthorized)
    end
  end

  it "does not tell an unknown token from a switched-off device by status alone" do
    get "/api/v1/catalog/screen", headers: headers
    expect(response).to have_http_status(:not_found)

    get "/api/v1/catalog/screen", headers: { "X-Api-Token" => "nope" }
    expect(response).to have_http_status(:unauthorized)
  end

  it "answers 404 catalog_off to the synthetic web device even with the switch on" do
    web = Device.web_reader!
    web.update_columns(catalog_enabled: true)
    token = "web-token-for-the-spec"
    web.update_columns(token_digest: Device.digest_token(token))

    routes.each do |verb, path|
      public_send(verb, path, headers: { "X-Api-Token" => token })

      expect(response).to have_http_status(:not_found)
      expect(response.parsed_body).to eq("ok" => false, "error" => "catalog_off")
    end
  end

  it "serves the catalog once the switch is on" do
    device.update!(catalog_enabled: true)

    get "/api/v1/catalog/screen", headers: headers

    expect(response).to have_http_status(:ok)
    expect(response.parsed_body).to include("ok" => true, "v" => 1, "screen" => "front")
    expect(response.media_type).to eq("application/json")
  end

  it "works with the bearer form of the token, like the rest of the device API" do
    device.update!(catalog_enabled: true)

    get "/api/v1/catalog/screen", headers: { "Authorization" => "Bearer #{device.raw_token}" }

    expect(response).to have_http_status(:ok)
  end
end
