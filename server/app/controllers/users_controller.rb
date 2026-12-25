# Admin-only account management. Admins invite readers (optionally
# fellow admins), name them, reset passwords, say who is a child and which
# categories that child sees (ChildCatalog), and revoke access. Guards keep the
# instance administrable: you can't delete yourself, make yourself a child, or
# demote/delete the last admin.
class UsersController < ApplicationController
  before_action :require_admin!
  before_action :set_user, only: [ :update, :destroy ]

  def index
    load_page
  end

  def create
    generated = params.dig(:user, :password).blank?
    attrs = user_params
    attrs[:password] = SecureRandom.base58(12) if generated

    user = User.new(attrs)
    if user.save
      # A generated password is rendered once, straight into this response
      # (@generated_password on the index view), never through the session
      # flash — flash round-trips the secret through the cookie/cache store
      # and shows it again on every later render until it's consumed. A
      # child's is not shown at all: it opens nothing.
      if generated && !user.child?
        @generated_password = attrs[:password]
        @created_email = user.email_address
        load_page
        flash.now[:notice] = "#{user.name} added."
        render :index
      else
        redirect_to users_path, notice: "#{user.name} added."
      end
    else
      redirect_to users_path, alert: user.errors.full_messages.to_sentence
    end
  end

  def update
    attrs = user_params
    attrs.delete(:password) if attrs[:password].blank?
    changing_password = attrs.key?(:password)
    if demoting_last_admin?(attrs)
      return redirect_to users_path, alert: "At least one admin must remain."
    end

    if @user.update(attrs)
      # An admin-issued password change must revoke what that password
      # opened (self-service reset already does this in PasswordsController)
      # — otherwise a stolen session outlives the credential change meant to
      # kill it. Scoped to password changes only so a plain email/admin-bit
      # edit doesn't log anybody out. Marking a child revokes too: a session
      # the child opened before could still become any reader.
      revoke_other_sessions if changing_password || (@user.saved_change_to_child? && @user.child?)
      redirect_to users_path, notice: "#{@user.name} updated."
    else
      redirect_to users_path, alert: @user.errors.full_messages.to_sentence
    end
  end

  def destroy
    return redirect_to users_path, alert: "You cannot delete your own account." if @user == Current.user
    if @user.admin? && User.where(admin: true).count == 1
      return redirect_to users_path, alert: "At least one admin must remain."
    end

    @user.destroy!
    revoke_other_sessions
    redirect_to users_path, notice: "#{@user.name} removed.", status: :see_other
  end

  private

  def load_page
    @users = User.by_name
    @user = User.new
    @import_tokens = ImportToken.includes(:user).by_name
  end

  def set_user
    @user = User.find(params[:id])
  end

  # A session is not tied to the user who signed in: once signed in, anyone
  # switches to any reader (SessionsController#update), so the one that a
  # removed user or an old password opened may be reading as somebody else by
  # now. Ending access therefore ends every session but the admin's own, and
  # everybody else signs in again.
  def revoke_other_sessions
    Session.where.not(id: Current.session.id).destroy_all
  end

  def user_params
    permitted = params.expect(user: [ :name, :email_address, :password, :admin, :child, child_categories: [] ])
    # Nobody edits their own admin bit or makes themselves a child (no
    # accidental lockout).
    permitted = permitted.except(:admin, :child, :child_categories) if @user == Current.user
    permitted
  end

  def demoting_last_admin?(attrs)
    @user.admin? && attrs.key?(:admin) &&
      ActiveModel::Type::Boolean.new.cast(attrs[:admin]) == false &&
      User.where(admin: true).count == 1
  end
end
