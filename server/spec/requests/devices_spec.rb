require "rails_helper"

RSpec.describe "Device settings", type: :request do
  let!(:user) { create(:user) }

  def sign_in(user, password: "password")
    post session_path, params: { email_address: user.email_address, password: password }
  end

  before { sign_in(user) }

  describe "pause, daemon report" do
    it "flips paused via PATCH" do
      device = create(:device, kind: "kindle")

      patch device_path(device), params: { device: { paused: "1" } }

      expect(device.reload.paused).to be true
    end

    it "shows the pause checkbox" do
      get device_path(create(:device, kind: "kindle"))

      expect(response.body).to include("Pause sync")
    end

    it "shows the daemon-reported state, clock-skew warning, features, errors and skips" do
      device = create(:device, kind: "kindle", daemon_paused: true, clock_skew_secs: 400,
                      daemon_features: { "lipc" => true, "removals" => false },
                      orphans: [ { "id" => "o1", "filename" => "Stray.azw3" } ])
      device.device_syncs.create!(error_count: 1, error_messages: [ "write failed: <b>x</b>" ],
                                  skipped: [ { "id" => "bk1", "reason" => "low_space" } ])

      get device_path(device)

      expect(response.body).to include("Unpause requested")
      expect(response.body).not_to include("paused locally")
      expect(response.body).to include("More than 120 s off")
      expect(response.body).to include("<code>lipc</code>").and include("<code>removals</code>")
      expect(response.body).to include("Stray.azw3")
      expect(response.body).to include("write failed: &lt;b&gt;x&lt;/b&gt;")
      expect(response.body).to include("low space")
    end

    it "lists the Folio Home feature among the daemon features that are on" do
      device = create(:device, kind: "kindle", daemon_features: { "home" => true, "lipc" => false })

      get device_path(device)

      expect(response.body).to include("<code>home</code>")
    end

    it "lists the reader positions feature with the others, on or off as the daemon reports it" do
      device = create(:device, kind: "kindle", daemon_features: { "home" => true, "positions" => true })
      get device_path(device)
      expect(Nokogiri::HTML(response.body).text).to match(/Daemon features on:\s*home, positions/)

      device.update!(daemon_features: { "home" => true, "positions" => false })
      get device_path(device)
      expect(Nokogiri::HTML(response.body).text).to match(/Daemon features on:\s*home\s*· off:\s*positions/)
    end

    it "does not warn about a small clock skew" do
      device = create(:device, kind: "kindle", clock_skew_secs: 30)

      get device_path(device)

      expect(response.body).not_to include("More than 120 s off")
    end

    it "words a negative skew as behind (no minus sign) and zero as in sync" do
      device = create(:device, kind: "kindle", clock_skew_secs: -30)
      get device_path(device)
      expect(response.body).to include("<b>30 s</b> behind the server")
      expect(response.body).not_to include("-30 s")

      device.update!(clock_skew_secs: 0)
      get device_path(device)
      expect(response.body).to include("<b>in sync</b>")
    end

    it "names a skipped book by its title" do
      book = create(:book, title: "Dune Messiah")
      device = create(:device, kind: "kindle")
      device.device_syncs.create!(skipped: [ { "id" => book.public_id, "reason" => "low_space" } ])

      get device_path(device)

      expect(response.body).to include("skipped Dune Messiah")
    end
  end

  describe "reader write-back toggle" do
    it "shows the toggle on a physical device's page" do
      device = create(:device, kind: "kindle")

      get device_path(device)

      expect(response.body).to include("Web reader position sync")
    end

    it "flips reader_writeback via PATCH" do
      device = create(:device, kind: "kindle", reader_writeback: false)

      patch device_path(device), params: { device: { reader_writeback: true } }

      expect(response).to redirect_to(device_path(device))
      expect(device.reload.reader_writeback).to be true
    end

    it "clears reader_writeback when the checkbox is unchecked (unchecked box sends '0')" do
      device = create(:device, kind: "kindle", reader_writeback: true)

      patch device_path(device), params: { device: { reader_writeback: "0" } }

      expect(device.reload.reader_writeback).to be false
    end
  end

  # The synthetic "web" device (Device.web_reader!) owns every web
  # annotation/reading-state row (dependent: :destroy) — it must never be
  # reachable through the device-management UI a user could stumble into
  # (e.g. by guessing its small sequential id), or its own "Remove device"
  # button would wipe every web highlight/note and Kindle write-back
  # history for the household.
  describe "scoping to physical devices" do
    it "404s on show/update/destroy for the synthetic web device" do
      device = Device.web_reader!

      get device_path(device)
      expect(response).to have_http_status(:not_found)

      patch device_path(device), params: { device: { reader_writeback: true } }
      expect(response).to have_http_status(:not_found)

      expect {
        delete device_path(device)
      }.not_to change(Device, :count)
      expect(response).to have_http_status(:not_found)
      expect(Device.exists?(device.id)).to be true
    end

    it "still allows show/update/destroy for a physical device" do
      device = create(:device, kind: "kindle")

      get device_path(device)
      expect(response).to have_http_status(:ok)

      expect {
        delete device_path(device)
      }.to change(Device, :count).by(-1)
    end
  end

  describe "POST /devices/:id/prefer" do
    it "sets only the signed-in user's preferred device" do
      other = create(:user, email_address: "other@example.com")
      device = create(:device, kind: "kindle")
      other_device = create(:device, kind: "kindle", name: "other-kindle")
      other.update!(preferred_device: other_device)

      post prefer_device_path(device)

      expect(response).to redirect_to(devices_path)
      expect(user.reload.preferred_device).to eq(device)
      expect(other.reload.preferred_device).to eq(other_device)
    end

    it "shows preferred state on the devices index" do
      device = create(:device, kind: "kindle")
      user.update!(preferred_device: device)

      get devices_path
      expect(response.body).to include("Preferred ✓")
      expect(response.body).not_to include("Used by default")
    end

    it "says which Kindle is used by default while the user chose none, and still lets them choose it" do
      create(:device, name: "kindle-attic", last_seen_at: 1.year.ago)
      in_use = create(:device, name: "kindle-kitchen", last_seen_at: 1.hour.ago)

      get devices_path

      row = Nokogiri::HTML(response.body).css(".device-row").select { |node| node.text.include?("Used by default") }.sole
      expect(row.at_css(".device-name").text).to eq("kindle-kitchen")
      expect(row.at_css("form[action='#{prefer_device_path(in_use)}']")).to be_present
    end
  end

  it "shows the address the Kindle has at home, or a dash" do
    device = create(:device, lan_address: "192.168.1.37")
    address = lambda do
      get device_path(device)
      fact = Nokogiri::HTML(response.body).css(".fact").find { |node| node.at_css(".fact-label").text == "Address at home" }
      fact.at_css(".fact-value").text
    end

    expect(address.call).to eq("192.168.1.37")
    device.update!(lan_address: nil)
    expect(address.call).to eq("—")
  end

  it "keeps a book for good when its removal at the end of its days is taken back" do
    delivery = create(:delivery, book: create(:book), device: create(:device), delivered_at: 15.days.ago, keep_days: 14)
    delivery.request_eviction!("expired")

    delete eviction_path(delivery_id: delivery.id)

    expect(delivery.reload).to have_attributes(evict_requested_at: nil, keep_days: nil)
  end

  describe "main user on device settings" do
    it "saves main_user_id from the device form" do
      device = create(:device, kind: "kindle")
      owner = create(:user, email_address: "owner@example.com")

      patch device_path(device), params: { device: { main_user_id: owner.id } }

      expect(device.reload.main_user).to eq(owner)
    end

    it "offers the readers by name, and names the main user on the devices index" do
      owner = create(:user, email_address: "s@example.com", name: "Serena")
      device = create(:device, kind: "kindle", main_user: owner)

      get device_path(device)
      page = Nokogiri::HTML(response.body)
      expect(page.css("#device_main_user_id option").map(&:text)).to eq([ "— none —", "Serena", "User" ])

      get devices_path
      expect(response.body).to include("main user Serena")
      expect(response.body).not_to include("s@example.com")
    end
  end

  describe "reader profiles" do
    let!(:device) { create(:device, kind: "kindle") }
    let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }

    it "is on for a new device, and the switch turns it off and on" do
      expect(device.reader_profiles).to be(true)

      patch device_path(device), params: { device: { reader_profiles: "0" } }
      expect(device.reload.reader_profiles).to be(false)

      patch device_path(device), params: { device: { reader_profiles: "1" } }
      expect(device.reload.reader_profiles).to be(true)
    end

    it "shows the switch with its help sentence" do
      get device_path(device)

      expect(response.body).to include(%(for="device_reader_profiles">Reader profiles</label>))
      expect(response.body).to include("tells this Kindle who reads here")
    end

    it "shows whose each book on the Kindle is" do
      hers = create(:delivery, book: create(:book), device: device, owner: serena, delivered_at: 1.day.ago)
      queued = create(:delivery, book: create(:book), device: device, owner: user)
      shared = create(:delivery, book: create(:book), device: device, delivered_at: 2.days.ago)
      create(:delivery, book: create(:book, title: "Going"), device: device, owner: serena, delivered_at: 3.days.ago,
                        evict_requested_at: 1.hour.ago)

      get device_path(device)

      page = Nokogiri::HTML(response.body)
      chosen = ->(delivery) { page.at_css("#owner_delivery_#{delivery.id} option[selected]").text }
      expect([ chosen.(hers), chosen.(queued), chosen.(shared) ]).to eq(%w[Serena User Everyone])
      expect(response.body).to include("· Serena&#39;s")
    end

    describe "giving every shared book to one reader" do
      let!(:shared_on_device) { create(:delivery, book: create(:book), device: device, delivered_at: 2.days.ago) }
      let!(:shared_queued) { create(:delivery, book: create(:book), device: device) }
      let!(:mine) { create(:delivery, book: create(:book), device: device, owner: user, delivered_at: 1.day.ago) }
      let!(:removed) { create(:delivery, book: create(:book), device: device, delivered_at: 9.days.ago, removed_at: 8.days.ago) }
      let!(:elsewhere) { create(:delivery, book: shared_queued.book, device: create(:device)) }

      it "offers it with the number of shared books" do
        get device_path(device)

        expect(response.body).to include("2 books here belong to everyone.")
        expect(response.body).to include(%(action="#{give_shared_device_path(device)}"))
      end

      it "gives them, and the reading the Kindle recorded for them, to the chosen reader" do
        sample = ReadingSample.create!(book: shared_on_device.book, device: device, sampled_at: 1.day.ago,
                                       progress_percent: 30, source: "kindle")

        post give_shared_device_path(device), params: { user_id: serena.id }

        expect(response).to redirect_to(device_path(device))
        expect(flash[:notice]).to eq("2 books on #{device.name} now belong to Serena.")
        expect([ shared_on_device, shared_queued ].map { |row| row.reload.owner }).to all(eq(serena))
        expect(sample.reload.user).to eq(serena)
      end

      it "leaves alone a book that has an owner, a removed one, and other Kindles" do
        post give_shared_device_path(device), params: { user_id: serena.id }

        expect(mine.reload.owner).to eq(user)
        expect(removed.reload.owner).to be_nil
        expect(elsewhere.reload.owner).to be_nil
      end

      it "no longer offers it once nothing is shared" do
        post give_shared_device_path(device), params: { user_id: serena.id }

        get device_path(device)

        expect(response.body).not_to include("belong to everyone")
      end
    end

    describe "a book several readers have a bookmark in" do
      let!(:book) { create(:book, title: "Stoner") }
      let!(:delivery) { create(:delivery, book: book, device: device, owner: user, delivered_at: 1.week.ago) }

      before do
        create(:reading_state, book: book, device: device, user: user, progress_percent: 61, content_mtime: 3.days.ago)
        create(:reading_state, book: book, device: device, user: serena, progress_percent: 12, content_mtime: 2.hours.ago)
      end

      def lines(page, heading)
        label = page.css("p.section-label").find { |node| node.text.start_with?(heading) }
        rows = []
        node = label.next_element
        while node && !node.matches?("p.section-label")
          rows << node.text.squish if node.matches?("div.file-row")
          node = node.next_element
        end
        rows
      end

      it "shows each reader's own progress by name on the book's one line under On device" do
        get device_path(device)

        on_device = lines(Nokogiri::HTML(response.body), "On device")
        expect(on_device.size).to eq(1)
        expect(on_device.first).to include("Serena read about 2 hours ago (~12%)").and include("User read 3 days ago (~61%)")
        expect(on_device.first).not_to include("never opened")
      end

      it "lists the book once under Recent reading, with its latest reader" do
        other = create(:book, title: "Solaris")
        create(:reading_state, book: other, device: device, progress_percent: 5, content_mtime: 1.day.ago)

        get device_path(device)

        recent = lines(Nokogiri::HTML(response.body), "Recent reading")
        expect(recent.map { |line| line[/\A\S+/] }).to eq(%w[Stoner Solaris])
        expect(recent.first).to include("Serena read about 2 hours ago").and include("~12%")
        expect(recent.last).to include("· read 1 day ago")
      end

      it "names nobody while Folio has a single reader" do
        serena.destroy!

        get device_path(device)

        on_device = lines(Nokogiri::HTML(response.body), "On device").sole
        expect(on_device).to include("· read 3 days ago (~61%)")
        expect(on_device).not_to include("User read")
      end
    end

    it "shows no owner controls while Folio has a single reader" do
      serena.destroy!
      create(:delivery, book: create(:book), device: device, delivered_at: 1.day.ago)

      get device_path(device)

      expect(response.body).not_to include("owner-select")
      expect(response.body).not_to include("belongs to everyone")
    end
  end

  describe "a Kindle that lets Folio delete no book (REMOVALS=0)" do
    let(:device) do
      create(:device, name: "kindle-one", daemon_features: { "removals" => false },
                      free_bytes: 300.megabytes, total_bytes: 8_000_000_000, low_space_threshold_mb: 500)
    end
    let(:book) { create(:book) }
    let!(:delivery) { create(:delivery, :delivered, book: book, device: device, delivered_at: 2.weeks.ago) }

    before { create(:book_file, book: book, format: "azw3", size: 250.megabytes) }

    it "is offered no removal on its page, which says why" do
      get device_path(device)

      expect(response.body).to include("Suggested removals").and include("REMOVALS is off in kindled&#39;s config")
      expect(response.body).not_to include("Remove from Kindle")
      expect(response.body).not_to include("Remove all suggested")
      expect(response.body).not_to include(evictions_path(delivery_id: delivery.id))
    end

    it "is not asked for one, whichever way the request comes" do
      post evictions_path(delivery_id: delivery.id)
      expect(response).to redirect_to(device_path(device))
      expect(flash[:alert]).to start_with("kindle-one does not let Folio delete books")

      post evict_suggested_device_path(device)
      expect(flash[:alert]).to start_with("kindle-one does not let Folio delete books")
      expect(delivery.reload).not_to be_evict_requested
    end

    it "is asked as usual once it reports the switch on, or when it never reported it" do
      [ { "removals" => true }, nil ].each do |features|
        delivery.cancel_eviction!
        device.update!(daemon_features: features)
        get device_path(device)
        expect(response.body).to include("Remove from Kindle")

        post evictions_path(delivery_id: delivery.id)
        expect(delivery.reload).to be_evict_requested
      end
    end
  end

  # Library::EvictionPlanner's criteria (finished/never opened/dormant) are
  # otherwise bare tokens on the page — see EvictionPlanner's header comment
  # for the thresholds these hints/legend must stay in sync with.
  describe "eviction reason explanations" do
    it "explains the suggested-removal criteria with a legend and a tooltip on each reason" do
      device = create(:device, free_bytes: 300.megabytes, total_bytes: 8_000_000_000, low_space_threshold_mb: 500)
      book = create(:book)
      create(:book_file, book: book, format: "azw3", size: 250.megabytes)
      create(:reading_state, book: book, device: device, progress_percent: 98, content_mtime: 2.days.ago)
      create(:delivery, :delivered, book: book, device: device, delivered_at: 2.weeks.ago)

      get device_path(device)

      expect(response.body).to include("How suggestions are chosen")
      expect(response.body).to include(%(title="Reading progress is above 96%."))
    end

    it "hints at an algorithmic reason queued for removal, but not a manually requested one" do
      device = create(:device)
      dormant_delivery = create(:delivery, :delivered, book: create(:book), device: device)
      dormant_delivery.request_eviction!("dormant 50 days")
      manual_delivery = create(:delivery, :delivered, book: create(:book), device: device)
      manual_delivery.request_eviction!("requested from web")

      get device_path(device)

      expect(response.body).to include(%(<span title="Last opened more than 45 days ago.">dormant 50 days</span>))
      expect(response.body).to include(%(<span>requested from web</span>))
    end

    it "says why a book whose days are over goes" do
      device = create(:device)
      create(:delivery, :delivered, book: create(:book), device: device).request_eviction!("expired")

      get device_path(device)

      expect(response.body).to include(%(title="Sent for a number of days only: they are over, and nobody made a note in it.">expired))
    end
  end

  describe "the Kindle catalog" do
    let!(:device) { create(:device, kind: "kindle") }

    it "has both switches off for a new device" do
      expect(device.catalog_enabled).to be(false)
      expect(device.catalog_notes).to be(false)
    end

    it "shows both switches, each with its help sentence" do
      get device_path(device)

      expect(response.body).to include("Catalog on the Kindle")
      expect(response.body).to include("Show notes and highlights on the Kindle")
      expect(response.body).to include("anyone holding the unlocked Kindle")
      expect(response.body).to include("it has no effect while the catalog is off")
    end

    it "saves each switch" do
      patch device_path(device), params: { device: { catalog_enabled: "1", catalog_notes: "1" } }

      expect(device.reload).to have_attributes(catalog_enabled: true, catalog_notes: true)

      patch device_path(device), params: { device: { catalog_enabled: "0", catalog_notes: "0" } }

      expect(device.reload).to have_attributes(catalog_enabled: false, catalog_notes: false)
    end

    it "leaves a switch alone when the form does not carry it" do
      device.update!(catalog_enabled: true)

      patch device_path(device), params: { device: { name: "Renamed" } }

      expect(device.reload).to have_attributes(name: "Renamed", catalog_enabled: true)
    end

    it "says what the Kindle side reports once the catalog is on" do
      device.update!(catalog_enabled: true)
      get device_path(device)
      expect(response.body).to include("not reported yet")

      device.update!(daemon_features: { "catalog" => true })
      get device_path(device)
      expect(response.body).to include("catalog on")

      device.update!(daemon_features: { "catalog" => false })
      get device_path(device)
      expect(response.body).to include("CATALOG=0")
    end

    it "labels a delivery that was sent from the Kindle, on the device page and the queue" do
      book = create(:book, title: "Sent By Tap")
      create(:delivery, book: book, device: device, requested_via: "kindle")
      create(:delivery, book: create(:book, title: "Sent By Web"), device: device, requested_via: "web")

      get device_path(device)
      expect(response.body.scan("sent from the Kindle").size).to eq(1)

      get queue_path
      expect(response.body.scan("sent from the Kindle").size).to eq(1)
    end
  end

  describe "children" do
    let!(:device) { create(:device, kind: "kindle") }

    def warning
      get device_path(device)
      Nokogiri::HTML(response.body).at_css("#children-warning")&.text&.squish
    end

    it "asks for no code, and warns of nothing, until there is a child" do
      expect(warning).to be_nil
      expect(response.body).not_to include("device_leave_code")

      create(:user, email_address: "egon@example.com", child: true)
      get device_path(device)

      expect(response.body).to include("device_leave_code")
      expect(Nokogiri::HTML(response.body).at_css("#leave-code-help").text.squish)
        .to include("It does not lock the books already on this Kindle")
    end

    it "warns while a child can still see every book on this Kindle" do
      create(:user, email_address: "egon@example.com", child: true)
      expect(warning).to include("this kindled still shows a child every book on the Kindle")

      device.update!(daemon_features: { "children" => true })
      expect(warning).to be_nil

      device.update!(reader_profiles: false)
      expect(warning).to include("Reader profiles is off")
    end

    it "takes four digits as the code, a blank for none, and nothing else" do
      patch device_path(device), params: { device: { leave_code: "0471" } }
      expect(device.reload.leave_code).to eq("0471")

      [ "471", "47110", "47a1", "4711\n1" ].each do |code|
        patch device_path(device), params: { device: { leave_code: code } }
        expect(flash[:alert]).to eq("Leave code must be four digits"), code.inspect
      end
      expect(device.reload.leave_code).to eq("0471")

      patch device_path(device), params: { device: { leave_code: "" } }
      expect(device.reload.leave_code).to be_nil
    end
  end

  describe "token regeneration" do
    let!(:device) { create(:device, kind: "kindle") }
    let!(:old_token) { device.raw_token }

    def shown_token
      flash[:notice][/New token for .+?: (\h{40})\./, 1]
    end

    it "replaces the token at once: the old one is refused, the new one works" do
      post regenerate_token_device_path(device)

      expect(response).to redirect_to(device_path(device))
      new_token = shown_token
      expect(new_token).to be_present
      expect(new_token).not_to eq(old_token)

      get "/api/v1/queue_version", headers: { "X-Api-Token" => old_token }
      expect(response).to have_http_status(:unauthorized)

      get "/api/v1/queue_version", headers: { "X-Api-Token" => new_token }
      expect(response).to have_http_status(:ok)
    end

    it "stores only the digest of the new token" do
      post regenerate_token_device_path(device)

      expect(device.reload.token_digest).to eq(Device.digest_token(shown_token))
      expect(Device.authenticate_by_token(shown_token)).to eq(device)
    end

    it "keeps the device and its history" do
      create(:delivery, device: device, delivered_at: Time.current)
      create(:reading_state, device: device)

      expect { post regenerate_token_device_path(device) }.not_to change { [ Device.count, Delivery.count, ReadingState.count ] }
    end

    it "does not show the token again on the device page" do
      post regenerate_token_device_path(device)
      token = shown_token

      follow_redirect!
      expect(response.body).to include(token)

      get device_path(device)
      expect(response.body).not_to include(token)
    end

    it "offers the button on the device page" do
      get device_path(device)

      expect(response.body).to include("Regenerate token")
    end

    it "404s for the synthetic web device and for an unknown one, and needs a signed-in user" do
      post regenerate_token_device_path(Device.web_reader!)
      expect(response).to have_http_status(:not_found)

      post regenerate_token_device_path(id: 0)
      expect(response).to have_http_status(:not_found)

      delete session_path
      post regenerate_token_device_path(device)
      expect(response).to redirect_to(new_session_path)
      expect(Device.authenticate_by_token(old_token)).to eq(device)
    end
  end
end
