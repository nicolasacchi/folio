require "rails_helper"

RSpec.describe KindleCatalog::SendCaps do
  include ActiveSupport::Testing::TimeHelpers

  let(:device) { create(:device, catalog_enabled: true) }
  let(:memory) { ActiveSupport::Cache::MemoryStore.new }

  before { allow(Rails).to receive(:cache).and_return(memory) }

  it "allows 30 sends a UTC day and refuses the next" do
    expect(described_class.exhausted?(device)).to be(false)

    29.times { described_class.reserve!(device) }
    expect(described_class.exhausted?(device)).to be(false)

    described_class.reserve!(device)
    expect(described_class.sent_today(device)).to eq(30)
    expect(described_class.exhausted?(device)).to be(true)
  end

  it "refuses the 31st reservation and leaves the count at 30" do
    30.times { expect(described_class.reserve!(device)).to be(true) }

    expect(described_class.reserve!(device)).to be(false)
    expect(described_class.sent_today(device)).to eq(30)
  end

  it "gives a reserved place back" do
    described_class.reserve!(device)
    described_class.release!(device)

    expect(described_class.sent_today(device)).to eq(0)
  end

  it "counts each device on its own" do
    described_class::DAILY.times { described_class.reserve!(device) }

    expect(described_class.exhausted?(create(:device))).to be(false)
  end

  it "starts again at midnight UTC" do
    travel_to(Time.utc(2026, 12, 21, 23, 59, 0)) do
      described_class::DAILY.times { described_class.reserve!(device) }
      expect(described_class.exhausted?(device)).to be(true)
    end

    travel_to(Time.utc(2026, 12, 22, 0, 1, 0)) do
      expect(described_class.exhausted?(device)).to be(false)
    end
  end

  it "is full at 50 pending deliveries, which do not include delivered or removed ones" do
    49.times { create(:delivery, device: device) }
    create(:delivery, device: device, delivered_at: Time.current)
    create(:delivery, device: device, delivered_at: 1.day.ago, removed_at: Time.current)
    expect(described_class.queue_full?(device)).to be(false)

    create(:delivery, device: device)
    expect(described_class.queue_full?(device)).to be(true)
  end

  it "does not fail without a working cache (the test store counts nothing)" do
    allow(Rails).to receive(:cache).and_return(ActiveSupport::Cache::NullStore.new)

    expect { described_class.reserve!(device) }.not_to raise_error
    expect(described_class.exhausted?(device)).to be(false)
  end
end
