# Per-device switch for reader profiles: whether the manifest tells this
# Kindle who the readers are (kindled 0.6.0 shows its People screen with two
# or more). On by default; off, the device is told about nobody.
#
# Like `users` (see AddNameToUsers), `devices` must never be rebuilt in a
# migration: users.preferred_device_id is ON DELETE SET NULL, and the DROP of
# a rebuild would empty it. Adding a column with a default is a plain ADD
# COLUMN; the way down is a raw DROP COLUMN because remove_column rebuilds.
class AddReaderProfilesToDevices < ActiveRecord::Migration[8.1]
  def up
    add_column :devices, :reader_profiles, :boolean, null: false, default: true
  end

  def down
    execute "ALTER TABLE devices DROP COLUMN reader_profiles"
  end
end
