# `paused` is the owner's switch (manifest v4: the daemon does nothing while
# it is set). The rest is what the daemon reports back after a pass: whether
# it is actually paused, its clock offset against the manifest, which
# features its config enables, and Kindle-side books the server no longer
# knows. All reported values are sanitized and capped in
# Api::V1::DeviceStatusesController.
class AddPauseAndDaemonReportToDevices < ActiveRecord::Migration[8.1]
  def change
    add_column :devices, :paused, :boolean, default: false, null: false
    add_column :devices, :daemon_paused, :boolean
    add_column :devices, :clock_skew_secs, :integer
    add_column :devices, :daemon_features, :json
    add_column :devices, :orphans, :json
  end
end
