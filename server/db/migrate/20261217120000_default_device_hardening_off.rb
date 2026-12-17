# New devices no longer opt in to the reader pin / experiment freeze: both
# make the daemon write outside the userstore (/var/local markers,
# iptables) and were only ever exercised on one hardware generation.
# Existing rows keep whatever they have — only the column default moves.
class DefaultDeviceHardeningOff < ActiveRecord::Migration[8.1]
  def change
    change_column_default :devices, :modern_reader_pinned, from: true, to: false
    change_column_default :devices, :freeze_experiments, from: true, to: false
  end
end
