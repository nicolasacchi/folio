# Children as readers. `users.child` marks one, `users.child_categories` is the
# list of categories (JSON) their catalog starts from, and `devices.leave_code`
# is the four digits a Kindle asks for before it leaves a child's profile (NULL:
# none are asked for).
#
# Neither table may be rebuilt here: see AddNameToUsers for what the DROP of a
# rebuild does to the columns that point at them. Adding a nullable column, or
# one with a default, is a plain ADD COLUMN; the way down is a raw DROP COLUMN
# because remove_column rebuilds.
class AddChildProfiles < ActiveRecord::Migration[8.1]
  def up
    add_column :users, :child, :boolean, null: false, default: false
    add_column :users, :child_categories, :text, null: false, default: '["fiction/kids_ya"]'
    add_column :devices, :leave_code, :string
  end

  def down
    execute "ALTER TABLE devices DROP COLUMN leave_code"
    execute "ALTER TABLE users DROP COLUMN child_categories"
    execute "ALTER TABLE users DROP COLUMN child"
  end
end
