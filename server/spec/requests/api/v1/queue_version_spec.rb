require 'rails_helper'

RSpec.describe "API v1 queue version", type: :request do
  include ActiveSupport::Testing::TimeHelpers

  let!(:device) { create(:device) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }

  def version
    get "/api/v1/queue_version", headers: headers
    response.parsed_body.fetch("version")
  end

  it "requires a token" do
    get "/api/v1/queue_version"
    expect(response).to have_http_status(:unauthorized)
  end

  it "starts at zero and moves when the queue changes" do
    expect(version).to eq(0)

    book = create(:book)
    create(:book_file, book: book, format: "azw3")
    delivery = nil
    travel_to(5.minutes.from_now) { delivery = create(:delivery, book: book, device: device) }
    first = version
    expect(first).to be > 0

    travel_to(10.minutes.from_now) { delivery.update!(evict_requested_at: Time.current) }
    expect(version).to be > first
  end

  it "moves when a queued book's file is re-prepared" do
    book = create(:book)
    file = create(:book_file, book: book, format: "azw3")
    create(:delivery, book: book, device: device)
    before = version

    travel_to(5.minutes.from_now) { file.update!(prepared_at: Time.current) }
    expect(version).to be > before
  end

  it "moves when another device pushes reading state for a queued book" do
    book = create(:book)
    create(:delivery, book: book, device: device)
    other = create(:device)
    before = version

    travel_to(5.minutes.from_now) { create(:reading_state, book: book, device: other) }
    expect(version).to be > before
  end

  # The version never falls: the daemon syncs at any other value.
  it "stays put when the newest change is deleted" do
    create(:delivery, book: create(:book), device: device, updated_at: 1.hour.ago)
    newest = create(:delivery, book: create(:book), device: device)

    expect { newest.book.destroy! }.not_to change { version }
  end

  describe "while people read queued books on the website, beside a Kindle that is awake" do
    let(:start) { Time.current.change(usec: 0) }
    let(:serena) { create(:user, email_address: "serena@example.com", updated_at: 1.day.ago) }
    let(:elmer) { create(:user, email_address: "elmer@example.com", updated_at: 1.day.ago) }

    before do
      device.update!(daemon_features: { "resume" => true })
    end

    # Where +reader+ left a book of the Kindle's yesterday.
    def place_of(reader)
      book = create(:book)
      create(:delivery, book: book, device: device, updated_at: 2.days.ago)
      create(:reader_position, book: book, user: reader, updated_at: 1.day.ago)
    end

    # Minutes after +start+ at which a probe, one every half minute, was
    # answered with another version. +page_turns+: { place => minutes }.
    def syncs(page_turns)
      last = version
      (0..180).filter_map do |half_minutes|
        minute = half_minutes / 2.0
        travel_to(start + minute.minutes) do
          page_turns.each { |place, minutes| place.update!(percent: minute) if minutes.include?(minute) }
          now = Device.find(device.id).queue_version
          expect(now).to be >= last
          (last = now) && minute if now != last
        end
      end
    end

    it "costs a slow reader's hour one sync, once they have stopped" do
      expect(syncs(place_of(serena) => (0..60).step(2).to_a)).to eq([ 65.0 ])
    end

    it "costs a fast reader's hour one sync, once they have stopped" do
      expect(syncs(place_of(serena) => (0..60).step(0.5).to_a)).to eq([ 65.0 ])
    end

    it "costs one for each of two readers, when each of them stops" do
      expect(syncs(place_of(serena) => (0..20).step(2).to_a, place_of(elmer) => (0..60).step(1).to_a)).to eq([ 25.0, 65.0 ])
    end

    it "hears of a place that came to rest after something else had changed" do
      place = place_of(serena)
      travel_to(start) { place.update!(percent: 12.0) }
      travel_to(start + 2.minutes) { create(:delivery, book: create(:book), device: device) }
      after_the_delivery = travel_to(start + 3.minutes) { version }

      travel_to(start + 6.minutes) { expect(version).to be > after_the_delivery }
    end

    it "costs nothing on a Kindle that does not open books there" do
      device.update!(daemon_features: { "resume" => false })

      expect(syncs(place_of(serena) => (0..60).step(2).to_a)).to eq([])
    end
  end

  describe "when a reader changes" do
    let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }

    it "moves when they are renamed" do
      expect { travel_to(5.minutes.from_now) { serena.update!(name: "Sere") } }.to change { version }
    end

    it "stays put for what no Kindle is told: a font, a password, an address, the Kindle they send to" do
      expect {
        travel_to(5.minutes.from_now) do
          serena.update_reader_preferences!("fontSize" => 140, "theme" => "dark")
          serena.update!(password: "another password")
          serena.update!(email_address: "serena.new@example.com")
          serena.update!(preferred_device: device)
        end
      }.not_to change { version }
      expect(serena.reload.reader_preferences).to include("fontSize" => 140, "theme" => "dark")
      expect(serena).to have_attributes(email_address: "serena.new@example.com", preferred_device: device)
    end
  end

  describe "with a child among the readers" do
    let!(:egon) { create(:user, email_address: "egon@example.com", child: true) }
    let!(:book) { create(:book, category: "fiction/kids_ya") }

    it "the Kindle hears of a hidden book at its next probe, and of one that is shown again" do
      before = version
      mark = nil
      travel_to(5.minutes.from_now) { mark = ChildBook.create!(user: egon, book: book, allowed: false) }
      hidden = version
      expect(hidden).to be > before

      travel_to(10.minutes.from_now) { mark.destroy! }
      expect(version).to be > hidden
    end

    it "hears at its next probe that a reader is a child, and that they no longer are" do
      before = version
      travel_to(5.minutes.from_now) { egon.update!(child: false) }
      grown_up = version
      expect(grown_up).to be > before

      travel_to(10.minutes.from_now) { egon.update!(child: true) }
      expect(version).to be > grown_up
    end

    it "is not woken for a child it is told nothing about" do
      device.update!(reader_profiles: false)

      expect { travel_to(5.minutes.from_now) { ChildBook.create!(user: egon, book: book, allowed: false) } }
        .not_to change { version }
    end
  end
end
