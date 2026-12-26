require 'rails_helper'

RSpec.describe "API v1 removals", type: :request do
  let!(:device) { create(:device) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }
  let!(:book) { create(:book) }
  let!(:delivery) do
    create(:delivery, :delivered, book: book, device: device).tap { |d| d.request_eviction!("finished") }
  end

  it "marks the delivery removed" do
    post "/api/v1/removals/#{delivery.id}/ack", headers: headers

    expect(response).to have_http_status(:ok)
    expect(response.parsed_body).to include("ok" => true)
    expect(delivery.reload).to be_removed
  end

  it "is idempotent" do
    2.times { post "/api/v1/removals/#{delivery.id}/ack", headers: headers }
    expect(response).to have_http_status(:ok)
  end

  it "sends a book again that was sent or kept while the Kindle was deleting it" do
    { sent: -> { Deliveries::Request.call(book: book, device: device) }, kept: -> { delivery.cancel_eviction! } }.each do |what, wish|
      delivery.update!(delivered_at: 1.day.ago, evict_requested_at: 1.minute.ago)
      wish.call

      post "/api/v1/removals/#{delivery.id}/ack", headers: headers

      expect(response).to have_http_status(:ok)
      expect(delivery.reload.status).to eq("queued"), what.to_s
    end
  end

  it "rejects acks for another device's delivery" do
    other = create(:device)
    post "/api/v1/removals/#{delivery.id}/ack", headers: { "X-Api-Token" => other.raw_token }

    expect(response).to have_http_status(:not_found)
    expect(delivery.reload).not_to be_removed
  end
end
