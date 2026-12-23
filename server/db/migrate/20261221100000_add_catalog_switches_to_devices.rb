# Per-device switches for the Kindle catalog (the device-token API under
# /api/v1/catalog). Both are off by default: a Kindle sees nothing of the
# catalog until the owner turns it on for that device. Notes and highlights
# have their own switch because they are the household's reading, not just
# its book list.
class AddCatalogSwitchesToDevices < ActiveRecord::Migration[8.1]
  def change
    change_table :devices, bulk: true do |t|
      t.boolean :catalog_enabled, null: false, default: false
      t.boolean :catalog_notes, null: false, default: false
    end
  end
end
