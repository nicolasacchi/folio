# What a sync pass actually went wrong with / skipped, as text (capped
# server-side) — the integer error_count alone says nothing about why.
class AddReportDetailsToDeviceSyncs < ActiveRecord::Migration[8.1]
  def change
    add_column :device_syncs, :error_messages, :json
    add_column :device_syncs, :skipped, :json
  end
end
