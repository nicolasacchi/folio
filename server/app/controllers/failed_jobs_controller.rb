# What an admin does about the background jobs that failed, one kind of job
# at a time. The list and its buttons live on the Catalog (library scan) page.
class FailedJobsController < ApplicationController
  before_action :require_admin!

  def try_again
    count = FailedJobs.try_again(job_class, up_to: newest_id)
    redirect_to library_scan_path,
      notice: "#{helpers.pluralize(count, "job")} queued again, after the other work of the same queue."
  end

  def dismiss
    count = FailedJobs.dismiss(job_class, up_to: newest_id)
    redirect_to library_scan_path, notice: "#{helpers.pluralize(count, "failed job")} dismissed."
  end

  private

  def job_class
    params.expect(:job_class)
  end

  # The newest failure the page showed: one that came later is left alone.
  def newest_id
    params.expect(:newest_id).to_i
  end
end
