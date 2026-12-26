require 'rails_helper'

# Rack::Attack is disabled in the test environment (see
# config/initializers/rack_attack.rb) so the throttles never make the rest
# of the suite flaky. This spec flips it on locally, against a real
# counting store (test's default :null_store never counts), and resets
# everything afterwards.
RSpec.describe "Device API rate limiting", type: :request do
  include ActiveSupport::Testing::TimeHelpers

  let!(:device) { create(:device) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }

  around do |example|
    original_enabled = Rack::Attack.enabled
    original_store = Rack::Attack.cache.store
    Rack::Attack.enabled = true
    Rack::Attack.cache.store = ActiveSupport::Cache::MemoryStore.new

    # The throttles count in fixed windows: pin the clock so a burst can
    # never straddle a window boundary and start counting from zero again.
    freeze_time { example.run }

    Rack::Attack.enabled = original_enabled
    Rack::Attack.cache.store = original_store
  end

  it "never throttles a burst well within the daemon's realistic sync traffic" do
    40.times { get "/api/v1/queue_version", headers: headers }

    expect(response).to have_http_status(:ok)
  end

  it "throttles a token once it blows well past the generous per-minute limit" do
    Rack::Attack::DEVICE_API_LIMIT.times do
      get "/api/v1/queue_version", headers: headers
    end
    expect(response).to have_http_status(:ok)

    get "/api/v1/queue_version", headers: headers
    expect(response).to have_http_status(:too_many_requests)
  end

  it "keys the throttle per device token, not globally" do
    other_device = create(:device)

    Rack::Attack::DEVICE_API_LIMIT.times do
      get "/api/v1/queue_version", headers: headers
    end

    get "/api/v1/queue_version", headers: { "X-Api-Token" => other_device.raw_token }
    expect(response).to have_http_status(:ok)
  end

  it "has the tighter limit of the large uploads on the looked-up words" do
    Rack::Attack::WRITE_HEAVY_LIMIT.times { put "/api/v1/vocabulary", headers: headers }
    expect(response).to have_http_status(:unprocessable_content)

    put "/api/v1/vocabulary", headers: headers
    expect(response).to have_http_status(:too_many_requests)
  end

  describe "book file path" do
    let(:file_path) { "/api/v1/books/nope/file" }

    it "counts GETs against their own, larger budget and not against the general one" do
      Rack::Attack::DEVICE_API_LIMIT.times { get file_path, headers: headers }
      get "/api/v1/queue_version", headers: headers
      expect(response).to have_http_status(:ok)
    end

    it "does not leave HEAD requests unthrottled (the general bucket counts every non-GET)" do
      Rack::Attack::DEVICE_API_LIMIT.times { head file_path, headers: headers }
      expect(response).not_to have_http_status(:too_many_requests)

      head file_path, headers: headers
      expect(response).to have_http_status(:too_many_requests)
    end

    it "throttles GETs once the file budget is spent" do
      Rack::Attack::FILE_LIMIT.times { get file_path, headers: headers }
      expect(response).not_to have_http_status(:too_many_requests)

      get file_path, headers: headers
      expect(response).to have_http_status(:too_many_requests)
    end
  end

  describe "books sent by other programs" do
    def send_as(token)
      put "/api/v1/library/not-a-key", headers: { "Authorization" => "Bearer #{token}" }
    end

    it "limits them to 20 a minute per token" do
      token = create(:import_token).raw_token
      Rack::Attack::LIBRARY_LIMIT.times { send_as(token) }
      expect(response).to have_http_status(:unprocessable_content)

      send_as(token)
      expect(response).to have_http_status(:too_many_requests)

      send_as("another")
      expect(response).to have_http_status(:unauthorized)
    end

    it "counts calls without a token by address, and none of them against the devices" do
      Rack::Attack::LIBRARY_LIMIT.times { put "/api/v1/library/not-a-key" }
      expect(response).to have_http_status(:unauthorized)

      put "/api/v1/library/not-a-key"
      expect(response).to have_http_status(:too_many_requests)

      (Rack::Attack::DEVICE_API_LIMIT + 1).times { |n| send_as("unknown-#{n}") }
      get "/api/v1/queue_version"
      expect(response).to have_http_status(:unauthorized)
    end
  end

  describe "what other programs read" do
    def read_as(token, path = "/api/v1/library")
      get path, headers: { "Authorization" => "Bearer #{token}" }
    end

    it "limits the list and the notes together to 120 a minute per token" do
      reader = create(:user)
      token = create(:import_token, user: reader).raw_token
      119.times { read_as(token) }
      read_as(token, "/api/v1/library/#{SecureRandom.uuid}/notes")
      expect(response).to have_http_status(:not_found)

      read_as(token)
      expect(response).to have_http_status(:too_many_requests)
      read_as(token, "/api/v1/library/#{SecureRandom.uuid}/notes")
      expect(response).to have_http_status(:too_many_requests)

      read_as(create(:import_token, user: reader).raw_token)
      expect(response).to have_http_status(:ok)
      put "/api/v1/library/not-a-key", headers: { "Authorization" => "Bearer #{token}" }
      expect(response).to have_http_status(:unprocessable_content)
    end
  end

  describe "the Kindle catalog" do
    let!(:device) { create(:device, catalog_enabled: true) }
    let(:book) { create(:book) }

    it "answers a throttled catalog request with JSON and a Retry-After, like every other catalog answer" do
      Rack::Attack::DEVICE_API_LIMIT.times { get "/api/v1/catalog/screen", headers: headers }
      expect(response).to have_http_status(:ok)

      get "/api/v1/catalog/screen", headers: headers

      expect(response).to have_http_status(:too_many_requests)
      expect(response.media_type).to eq("application/json")
      expect(response.parsed_body).to eq("ok" => false, "error" => "rate_limited")
      expect(response.parsed_body).to have_shape_of("error-rate-limited")
      expect(response.headers["Retry-After"].to_i).to be_between(1, 60)
    end

    it "leaves every other path's throttled answer as it was: text/plain, Retry later" do
      Rack::Attack::DEVICE_API_LIMIT.times { get "/api/v1/queue_version", headers: headers }

      get "/api/v1/queue_version", headers: headers

      expect(response).to have_http_status(:too_many_requests)
      expect(response.media_type).to eq("text/plain")
      expect(response.body).to eq("Retry later\n")
      expect(response.headers["Retry-After"]).to be_present
    end

    it "counts a claim against the same limit as the other POSTs" do
      Rack::Attack::CATALOG_MUTATION_LIMIT.times do
        post "/api/v1/catalog/books/#{book.public_id}/eviction/cancel", headers: headers
      end

      post "/api/v1/catalog/books/#{book.public_id}/reader?u=1", headers: headers

      expect(response).to have_http_status(:too_many_requests)
      expect(response.parsed_body).to eq("ok" => false, "error" => "rate_limited")
    end

    it "limits the POSTs to 20 a minute per token, apart from reads" do
      Rack::Attack::CATALOG_MUTATION_LIMIT.times do
        post "/api/v1/catalog/books/#{book.public_id}/eviction/cancel", headers: headers
        expect(response).to have_http_status(:conflict)
      end

      post "/api/v1/catalog/books/#{book.public_id}/eviction/cancel", headers: headers
      expect(response).to have_http_status(:too_many_requests)
      expect(response.parsed_body).to eq("ok" => false, "error" => "rate_limited")

      get "/api/v1/catalog/screen", headers: headers
      expect(response).to have_http_status(:ok)
    end

    it "keys the mutation limit by token, not globally" do
      Rack::Attack::CATALOG_MUTATION_LIMIT.times do
        post "/api/v1/catalog/books/#{book.public_id}/eviction/cancel", headers: headers
      end
      other = create(:device, catalog_enabled: true)

      post "/api/v1/catalog/books/#{book.public_id}/eviction/cancel", headers: { "X-Api-Token" => other.raw_token }

      expect(response).to have_http_status(:conflict)
    end

    it "does not apply the mutation limit to POSTs elsewhere in the device API" do
      (Rack::Attack::CATALOG_MUTATION_LIMIT + 1).times { post "/api/v1/device/status", headers: headers }

      expect(response).not_to have_http_status(:too_many_requests)
    end
  end
end
