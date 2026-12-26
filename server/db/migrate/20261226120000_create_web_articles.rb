# A page of the web that somebody asked to have as a book, and how far that is.
class CreateWebArticles < ActiveRecord::Migration[8.1]
  def change
    create_table :web_articles do |t|
      t.references :user, null: false, foreign_key: { on_delete: :cascade }
      t.references :book, foreign_key: { on_delete: :nullify }
      t.references :device, foreign_key: { on_delete: :nullify }
      t.text :url, null: false
      t.text :final_url
      t.string :title
      t.string :site
      t.string :status, null: false, default: "pending"
      t.text :error
      t.datetime :finished_at
      t.timestamps
    end
    add_index :web_articles, [ :user_id, :created_at ]
  end
end
