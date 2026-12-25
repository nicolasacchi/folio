require "rails_helper"

RSpec.describe ImportToken do
  include ActiveSupport::Testing::TimeHelpers

  it "is found by the token it showed once, of which only the digest is stored" do
    token = create(:import_token)
    raw = token.raw_token

    expect(described_class.authenticate(raw)).to eq(token)
    expect(described_class.authenticate(raw.reverse)).to be_nil
    expect(described_class.authenticate(nil)).to be_nil
    expect(described_class.find(token.id).raw_token).to be_nil
    expect(token.attributes.values).not_to include(raw)
  end

  it "sends books for a grown-up only" do
    egon = create(:user, email_address: "egon@example.com", name: "Egon", child: true)

    expect(build(:import_token, user: egon)).not_to be_valid
  end

  it "goes with its reader" do
    token = create(:import_token)

    token.user.destroy!

    expect(described_class.exists?(token.id)).to be(false)
  end

  it "notes when it was last used, once a minute at most" do
    token = create(:import_token)

    freeze_time do
      first = Time.current
      token.touch_last_used!
      travel 30.seconds
      token.touch_last_used!
      expect(token.reload.last_used_at).to eq(first)

      travel 31.seconds
      token.touch_last_used!
      expect(token.reload.last_used_at).to eq(Time.current)
    end
  end
end
