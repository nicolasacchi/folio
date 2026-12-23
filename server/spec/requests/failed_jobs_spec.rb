require "rails_helper"

RSpec.describe "Failed jobs", type: :request do
  include FailedJobRows

  let!(:admin) { create(:user, email_address: "nicola@example.com", admin: true) }
  let!(:reader) { create(:user, email_address: "serena@example.com") }
  let(:page) { Nokogiri::HTML(response.body) }

  def sign_in(user)
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  # Sends the form of the page's first button with this text, as a browser does.
  def press(text)
    form = page.css("form").find { |candidate| candidate.at_css("button")&.text == text }
    post form["action"], params: form.css("input[type=hidden]").to_h { |field| [ field["name"], field["value"] ] }
  end

  describe "as an admin" do
    before { sign_in(admin) }

    it "shows neither a section nor a count while nothing failed" do
      get library_scan_path

      expect(response.body).not_to include("Failed jobs")
      expect(page.css("nav a").map(&:text)).not_to include(a_string_starting_with("Catalog ("))
    end

    it "shows each kind of job by a readable name with its count, error and books" do
      book = create(:book, title: "Dune")
      2.times { fail_job(IndexBookJob.new(book.id), error: RuntimeError.new("no <space> left\nbacktrace"), at: 3.days.ago) }

      get library_scan_path

      row = page.css(".file-row").find { |candidate| candidate.text.include?("Search index") }
      expect(row.text).to include("2 failed").and include("last one 3 days ago").and include("no <space> left")
      expect(row.text).not_to include("backtrace")
      expect(row.at_css("a[href='#{book_path(book)}']").text).to eq("Dune")
    end

    it "says which catalog operation failed" do
      fail_job(CatalogOperationJob.new("merge_duplicates"))

      get library_scan_path

      expect(page.at_css(".file-row").text).to include("Catalog operation").and include("Merge duplicates")
    end

    it "shows a kind of job that has no name of its own by its class" do
      fail_job(SweepOrphanedArtifactsJob.new)

      get library_scan_path

      expect(page.at_css(".file-row b").text).to eq("Sweep orphaned artifacts")
    end

    it "still shows a failure whose book was deleted" do
      book = create(:book)
      fail_job(IndexBookJob.new(book.id))
      book.destroy!

      get library_scan_path

      expect(response).to have_http_status(:ok)
      expect(page.at_css(".file-row").text).to include("1 failed")
    end

    it "counts the failures in the navigation of every page, on phones too" do
      3.times { fail_job(IndexBookJob.new(create(:book).id)) }

      get root_path

      expect(page.at_css(".site-header nav a[href='#{library_scan_path}']").text).to eq("Catalog (3)")
      expect(page.at_css(".bottom-nav a[href='#{library_scan_path}']").text).to eq("Catalog (3)")
    end

    it "queues the jobs again with Try again" do
      job = fail_job(IndexBookJob.new(create(:book).id))
      get library_scan_path

      press "Try again"

      expect(response).to redirect_to(library_scan_path)
      expect(flash[:notice]).to start_with("1 job queued again")
      expect(SolidQueue::ReadyExecution.pluck(:job_id)).to eq([ job.id ])
      expect(SolidQueue::FailedExecution.count).to eq(0)
    end

    it "forgets the jobs with Dismiss" do
      job = fail_job(IndexBookJob.new(create(:book).id))
      get library_scan_path

      press "Dismiss"

      expect(response).to redirect_to(library_scan_path)
      expect(flash[:notice]).to eq("1 failed job dismissed.")
      expect(SolidQueue::Job.exists?(job.id)).to be(false)
    end
  end

  describe "as anyone else" do
    let!(:job) { fail_job(IndexBookJob.new(create(:book).id)) }
    let(:fields) { { job_class: "IndexBookJob", newest_id: SolidQueue::FailedExecution.maximum(:id) } }

    it "shows a reader who is no admin nothing about failed jobs" do
      sign_in(reader)

      get library_scan_path

      expect(response.body).not_to include("Failed jobs")
      expect(page.css("nav a").map(&:text)).not_to include("Catalog (1)")
    end

    it "refuses both actions to a reader who is no admin" do
      sign_in(reader)

      [ try_again_failed_jobs_path, dismiss_failed_jobs_path ].each do |path|
        post path, params: fields

        expect(response).to redirect_to(root_path)
      end
      expect(SolidQueue::FailedExecution.pluck(:job_id)).to eq([ job.id ])
    end

    it "asks somebody who is not signed in to sign in" do
      post dismiss_failed_jobs_path, params: fields

      expect(response).to redirect_to(new_session_path)
      expect(SolidQueue::FailedExecution.pluck(:job_id)).to eq([ job.id ])
    end
  end
end
