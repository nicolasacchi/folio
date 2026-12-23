require 'rails_helper'

RSpec.describe "User management", type: :request do
  let!(:admin) { create(:user, email_address: "admin@example.com", admin: true) }

  def sign_in(user, password: "password")
    post session_path, params: { email_address: user.email_address, password: password }
  end

  describe "access" do
    it "hides the page from non-admins" do
      reader = create(:user, email_address: "reader@example.com")
      sign_in(reader)

      get users_path
      expect(response).to redirect_to(root_path)
    end

    it "shows the page to admins" do
      sign_in(admin)
      get users_path
      expect(response.body).to include("admin@example.com")
    end

    it "lists every reader by name, with the email beside it" do
      create(:user, email_address: "serena@example.com", name: "Serena")
      sign_in(admin)

      get users_path

      expect(response.body).to include("<b>Serena</b>").and include("serena@example.com")
      expect(response.body).to include("<b>Admin</b>")
    end
  end

  describe "create" do
    before { sign_in(admin) }

    it "adds a user with a given password" do
      post users_path, params: { user: { email_address: "new@example.com", password: "s3cretpass" } }

      expect(response).to redirect_to(users_path)
      expect(User.find_by(email_address: "new@example.com")).to be_present
      expect(User.find_by(email_address: "new@example.com").admin).to be(false)
    end

    it "generates a password when blank and shows it once" do
      generated = "OnceShown9ab"
      allow(SecureRandom).to receive(:base58).with(12).and_return(generated)

      post users_path, params: { user: { email_address: "gen@example.com", password: "" } }

      expect(response).to have_http_status(:ok)
      expect(response.body).to include("Password:")
      expect(response.body).to include(generated)
      expect(response.body).to include("gen@example.com")
      expect(User.find_by(email_address: "gen@example.com")).to be_present
    end

    it "adds a user under the given name" do
      post users_path, params: { user: { name: "Serena", email_address: "s.rossi@example.com", password: "s3cretpass" } }

      expect(User.find_by(email_address: "s.rossi@example.com").name).to eq("Serena")
      expect(flash[:notice]).to eq("Serena added.")
    end

    it "names a user after the email when the name is left blank" do
      post users_path, params: { user: { name: "", email_address: "serena@example.com", password: "s3cretpass" } }

      expect(User.find_by(email_address: "serena@example.com").name).to eq("Serena")
    end

    it "refuses a name that is too long, and adds nobody" do
      expect {
        post users_path, params: { user: { name: "S" * 25, email_address: "serena@example.com", password: "s3cretpass" } }
      }.not_to change(User, :count)

      expect(flash[:alert]).to include("Name")
    end

    it "can add another admin" do
      post users_path, params: { user: { email_address: "second@example.com", password: "s3cretpass", admin: "1" } }
      expect(User.find_by(email_address: "second@example.com")).to be_admin
    end
  end

  describe "update" do
    before { sign_in(admin) }

    it "resets a password" do
      reader = create(:user, email_address: "reader@example.com")
      patch user_path(reader), params: { user: { password: "newpassword" } }

      expect(reader.reload.authenticate("newpassword")).to be_truthy
    end

    it "renames a reader, and their own name too" do
      reader = create(:user, email_address: "reader@example.com")

      patch user_path(reader), params: { user: { name: "Serena", password: "" } }
      patch user_path(admin), params: { user: { name: "Nicola", password: "" } }

      expect(reader.reload.name).to eq("Serena")
      expect(admin.reload.name).to eq("Nicola")
      expect(reader.reload.authenticate("password")).to be_truthy
    end

    it "refuses a blank name and keeps the old one" do
      reader = create(:user, email_address: "reader@example.com", name: "Serena")

      patch user_path(reader), params: { user: { name: " ", password: "" } }

      expect(reader.reload.name).to eq("Serena")
      expect(flash[:alert]).to include("Name")
    end

    it "never lets an admin demote themselves" do
      patch user_path(admin), params: { user: { admin: "0", password: "" } }
      expect(admin.reload).to be_admin
    end

    it "revokes the target user's sessions when an admin changes their password" do
      reader = create(:user, email_address: "reader@example.com")
      reader.sessions.create!(ip_address: "1.1.1.1", user_agent: "kindle")

      patch user_path(reader), params: { user: { password: "newpassword" } }

      expect(reader.sessions.count).to eq(0)
    end

    # A session can be any reader (PATCH /session), so the one the old
    # password opened may no longer carry that user's id.
    it "ends every session but the admin's own on a password change, whoever each is reading as now" do
      reader = create(:user, email_address: "reader@example.com")
      other = create(:user, email_address: "other@example.com")
      switched = reader.sessions.create!(ip_address: "1.1.1.1", user_agent: "phone")
      switched.update!(user: other)
      bystander = other.sessions.create!(ip_address: "2.2.2.2", user_agent: "laptop")
      mine = Session.find_by!(user: admin)

      patch user_path(reader), params: { user: { password: "newpassword" } }

      expect(Session.all).to contain_exactly(mine)
      expect(Session.where(id: [ switched.id, bystander.id ])).to be_empty
      get users_path
      expect(response).to have_http_status(:ok)
    end

    it "keeps the admin signed in when they change their own password, and ends the other sessions" do
      elsewhere = admin.sessions.create!(ip_address: "3.3.3.3", user_agent: "old phone")

      patch user_path(admin), params: { user: { password: "newpassword" } }

      expect(Session.where(id: elsewhere.id)).to be_empty
      get users_path
      expect(response).to have_http_status(:ok)
    end

    it "does not revoke sessions on a plain (non-password) update" do
      reader = create(:user, email_address: "reader@example.com")
      reader.sessions.create!(ip_address: "1.1.1.1", user_agent: "kindle")

      patch user_path(reader), params: { user: { email_address: "reader2@example.com", password: "" } }

      expect(reader.sessions.count).to eq(1)
    end

    it "refuses to demote the last admin" do
      # The self-edit guard already strips :admin; simulate a second admin
      # demoting path where the target is the only admin.
      other_admin = create(:user, email_address: "other@example.com", admin: true)
      admin.update!(admin: false)
      sign_in(other_admin)

      patch user_path(other_admin), params: { user: { admin: "0", password: "" } }
      expect(other_admin.reload).to be_admin
    end
  end

  describe "destroy" do
    before { sign_in(admin) }

    it "removes a user and their sessions" do
      reader = create(:user, email_address: "reader@example.com")
      delete user_path(reader)

      expect(User.find_by(email_address: "reader@example.com")).to be_nil
    end

    it "ends every session but the admin's own, so one that switched reader does not outlive the removal" do
      reader = create(:user, email_address: "reader@example.com")
      other = create(:user, email_address: "other@example.com")
      switched = reader.sessions.create!(ip_address: "1.1.1.1", user_agent: "phone")
      switched.update!(user: other)
      still_theirs = reader.sessions.create!(ip_address: "1.1.1.2", user_agent: "tablet")
      mine = Session.find_by!(user: admin)

      delete user_path(reader)

      expect(Session.all).to contain_exactly(mine)
      expect(Session.where(id: [ switched.id, still_theirs.id ])).to be_empty
      get users_path
      expect(response).to have_http_status(:ok)
    end

    it "says who gets signed out before removing" do
      create(:user, email_address: "reader@example.com", name: "Marco")

      get users_path

      expect(response.body).to include("Everyone but you will be signed out")
      expect(response.body).to include("signs out everyone but you")
    end

    it "ends no session when the removal is refused" do
      other = create(:user, email_address: "other@example.com")
      theirs = other.sessions.create!(ip_address: "2.2.2.2", user_agent: "laptop")

      delete user_path(admin)

      expect(Session.where(id: theirs.id)).to exist
    end

    it "refuses to delete yourself" do
      delete user_path(admin)
      expect(User.find_by(id: admin.id)).to be_present
    end
  end
end
