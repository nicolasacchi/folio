# Failed executions in the queue database, as a worker leaves them.
module FailedJobRows
  # +job+: an Active Job instance, e.g. IndexBookJob.new(book.id). Returns its
  # Solid Queue job.
  def fail_job(job, error: RuntimeError.new("boom"), at: Time.current)
    row = SolidQueue::Job.enqueue(job)
    row.ready_execution.destroy!
    row.failed_with(error)
    SolidQueue::FailedExecution.where(job_id: row.id).update_all(created_at: at)
    row
  end
end
