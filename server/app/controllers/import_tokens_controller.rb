# The programs that may send books, on the Users page (admins only).
class ImportTokensController < ApplicationController
  before_action :require_admin!

  # The new token is rendered once, straight into this response, never through
  # the flash: see UsersController#create.
  def create
    token = ImportToken.new(params.expect(import_token: [ :name, :user_id ]))
    unless token.save
      return redirect_to users_path, alert: token.errors.full_messages.to_sentence
    end

    @new_token = token
    @users = User.by_name
    @user = User.new
    @import_tokens = ImportToken.includes(:user).by_name
    no_store
    flash.now[:notice] = "“#{token.name}” can now send books for #{token.user.name}."
    render "users/index"
  end

  def destroy
    token = ImportToken.find(params[:id])
    token.destroy!
    redirect_to users_path, notice: "“#{token.name}” can no longer send books.", status: :see_other
  end
end
