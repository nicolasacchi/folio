# Recomputes one reader's catalog picks ("For <Name>" on the Kindle, see
# KindleCatalog::Picks) and leaves them in Rails.cache. The catalog API only
# ever reads that cache: the nearest-neighbour search can outlast the time a
# Kindle waits for an answer, so it runs here. Queued by the request that
# finds the picks missing or stale, at most once per reader at a time.
class RefreshReaderPicksJob < ApplicationJob
  queue_as :default

  def perform(user_id)
    reader = User.find_by(id: user_id)
    KindleCatalog::Picks.refresh!(reader) if reader
  end
end
