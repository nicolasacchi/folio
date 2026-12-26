# The address the Kindle has at home, as it says it with each sync: a router
# gives it a new one whenever its Wi-Fi comes back.
class AddLanAddressToDevices < ActiveRecord::Migration[8.1]
  def change
    add_column :devices, :lan_address, :string
  end
end
