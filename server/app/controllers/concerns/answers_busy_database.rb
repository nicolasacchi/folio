# A write stuck behind the busy timeout (bulk jobs hold SQLite's write lock) is
# a retry-later, not a server bug: a program that calls the API tries again
# anyway.
module AnswersBusyDatabase
  extend ActiveSupport::Concern

  included do
    rescue_from ActiveRecord::StatementTimeout do
      response.headers["Retry-After"] = "60"
      render json: { error: "database busy" }, status: :service_unavailable
    end
  end
end
