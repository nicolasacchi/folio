require "rails_helper"
require Rails.root.join("db/migrate/20261222120000_add_user_to_annotations")

# AddUserToAnnotations, run the way the migrator runs it (in a transaction,
# foreign keys on) against a small database of its own. It rebuilds
# `annotations` and nothing else: like the reader-profile migrations it must
# not empty a link to `users` or `devices`.
RSpec.describe "Annotation reader migration" do
  let(:db) { ActiveRecord::ConnectionAdapters::SQLite3Adapter.new(adapter: "sqlite3", database: ":memory:") }

  before do
    db.create_table(:users) do |t|
      t.string :email_address, null: false
      t.integer :preferred_device_id
    end
    db.create_table(:devices) do |t|
      t.string :name, null: false
      t.integer :main_user_id
      t.foreign_key :users, column: :main_user_id, on_delete: :nullify
    end
    db.add_foreign_key :users, :devices, column: :preferred_device_id, on_delete: :nullify
    db.create_table(:books) { |t| t.string :title }
    db.create_table(:annotations) do |t|
      t.references :book, null: true, foreign_key: true
      t.references :device, null: false, foreign_key: true
      t.string :kind, null: false, default: "highlight"
      t.string :fingerprint, null: false
      t.text :content
    end
    db.add_index :annotations, [ :device_id, :fingerprint ], unique: true

    db.execute("INSERT INTO users (id, email_address) VALUES (1, 'nicola@example.com'), (2, 'serena@example.com')")
    db.execute("INSERT INTO devices (id, name, main_user_id) VALUES (3, 'kindle-pw12', 1)")
    db.execute("UPDATE users SET preferred_device_id = 3")
    db.execute("INSERT INTO books (id, title) VALUES (1, 'Lo straniero')")
    db.execute("INSERT INTO annotations (id, book_id, device_id, kind, fingerprint, content) VALUES " \
               "(1, 1, 3, 'highlight', 'fp-1', 'Oggi la mamma è morta.'), (2, NULL, 3, 'note', 'fp-2', 'Xx')")
  end

  after { db.disconnect! }

  def migrate(direction)
    ActiveRecord::Migration.suppress_messages do
      db.transaction { AddUserToAnnotations.new.exec_migration(db, direction) }
    end
  end

  def annotations(columns) = db.select_rows("SELECT #{columns} FROM annotations ORDER BY id")

  def links
    { main_user: db.select_value("SELECT main_user_id FROM devices WHERE id = 3"),
      preferred: db.select_values("SELECT preferred_device_id FROM users ORDER BY id") }
  end

  it "leaves every annotation as it was, nobody's, and keeps the links to users and devices" do
    migrate(:up)

    expect(annotations("book_id, device_id, kind, fingerprint, content, user_id")).to eq([
      [ 1, 3, "highlight", "fp-1", "Oggi la mamma è morta.", nil ],
      [ nil, 3, "note", "fp-2", "Xx", nil ]
    ])
    expect(links).to eq(main_user: 1, preferred: [ 3, 3 ])
    expect(db.indexes(:annotations).map(&:columns)).to include([ "user_id" ], [ "device_id", "fingerprint" ])
  end

  it "then takes a reader, refuses one who does not exist, and makes a deleted reader's annotations nobody's" do
    migrate(:up)
    db.execute("UPDATE annotations SET user_id = 2")

    expect { db.execute("UPDATE annotations SET user_id = 9 WHERE id = 1") }.to raise_error(ActiveRecord::InvalidForeignKey)
    db.execute("DELETE FROM users WHERE id = 2")

    expect(annotations("id, user_id")).to eq([ [ 1, nil ], [ 2, nil ] ])
    expect(db.select_value("SELECT main_user_id FROM devices WHERE id = 3")).to eq(1)
  end

  it "goes down to annotations without a reader, with every row and link kept, and up again" do
    migrate(:up)
    db.execute("UPDATE annotations SET user_id = 2 WHERE id = 1")

    migrate(:down)

    expect(db.column_exists?(:annotations, :user_id)).to be(false)
    expect(annotations("book_id, device_id, kind, fingerprint, content")).to eq([
      [ 1, 3, "highlight", "fp-1", "Oggi la mamma è morta." ],
      [ nil, 3, "note", "fp-2", "Xx" ]
    ])
    expect(links).to eq(main_user: 1, preferred: [ 3, 3 ])

    migrate(:up)
    expect(annotations("id, user_id")).to eq([ [ 1, nil ], [ 2, nil ] ])
  end
end
