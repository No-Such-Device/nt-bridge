#include <gtk/gtk.h>
#include <glib/gstdio.h>
#include <json-glib/json-glib.h>
#include <libayatana-appindicator/app-indicator.h>

// All callbacks run on GTK's main loop. One application owns at most one child.
static GtkApplication *app;
static GtkWidget *window, *summary, *details, *button, *login;
static GtkWidget *menu_status, *menu_details, *menu_toggle, *menu_login;
static AppIndicator *indicator;
static GSubprocess *child;
static GDataInputStream *reports;
static char *executable, *remember, *autostart, *failure;
static gboolean stopping, quitting, has_tray, testing;
static int cycles;

static void render(const char *state, const char *text, const char *action) {
    gtk_label_set_text(GTK_LABEL(summary), state);
    gtk_label_set_text(GTK_LABEL(details), text);
    gtk_widget_set_visible(details, *text != 0);
    gtk_button_set_label(GTK_BUTTON(button), action);
    gtk_widget_set_sensitive(button, !stopping);
    gtk_menu_item_set_label(GTK_MENU_ITEM(menu_status), state);
    gtk_menu_item_set_label(GTK_MENU_ITEM(menu_details), text);
    gtk_widget_set_visible(menu_details, *text != 0);
    gtk_menu_item_set_label(GTK_MENU_ITEM(menu_toggle), action);
    gtk_widget_set_sensitive(menu_toggle, !stopping);
    app_indicator_set_title(indicator, state);
}

static void show_error(const char *message) {
    GtkWidget *dialog = gtk_message_dialog_new(GTK_WINDOW(window), GTK_DIALOG_MODAL,
        GTK_MESSAGE_ERROR, GTK_BUTTONS_CLOSE, "%s", message);
    g_signal_connect_swapped(dialog, "response", G_CALLBACK(gtk_widget_destroy), dialog);
    gtk_widget_show(dialog);
}

static void preference(const char *path, const char *contents) {
    g_autofree char *dir = g_path_get_dirname(path);
    g_autoptr(GError) error = NULL;
    if (contents) {
        g_mkdir_with_parents(dir, 0700);
        if (!g_file_set_contents(path, contents, -1, &error)) show_error(error->message);
    } else if (g_unlink(path) && errno != ENOENT) {
        show_error(g_strerror(errno));
    }
}

static void sync_login(void) {
    gboolean active = g_file_test(autostart, G_FILE_TEST_EXISTS);
    gtk_toggle_button_set_active(GTK_TOGGLE_BUTTON(login), active);
    gtk_check_menu_item_set_active(GTK_CHECK_MENU_ITEM(menu_login), active);
}

static void set_login(GtkWidget *source, gpointer unused) {
    gboolean active = source == login ? gtk_toggle_button_get_active(GTK_TOGGLE_BUTTON(login))
        : gtk_check_menu_item_get_active(GTK_CHECK_MENU_ITEM(menu_login));
    if (active == g_file_test(autostart, G_FILE_TEST_EXISTS)) return;
    // AppImage mounts change each launch. Register the user's actual image path.
    const char *path = g_getenv("APPIMAGE");
    if (!path) path = executable;
    g_autoptr(GString) quoted = g_string_new("\"");
    for (; *path; path++) {
        if (strchr("\"\\`$", *path)) g_string_append_c(quoted, '\\');
        if (*path == '%') g_string_append_c(quoted, '%');
        g_string_append_c(quoted, *path);
    }
    g_string_append_c(quoted, '"');
    g_autoptr(GKeyFile) file = g_key_file_new();
    g_key_file_set_string(file, "Desktop Entry", "Type", "Application");
    g_key_file_set_string(file, "Desktop Entry", "Name", "NT Bridge");
    g_key_file_set_string(file, "Desktop Entry", "Exec", quoted->str);
    g_autofree char *data = g_key_file_to_data(file, NULL, NULL);
    preference(autostart, active ? data : NULL);
    sync_login();
}

static void finished(GObject *source, GAsyncResult *result, gpointer unused) {
    g_subprocess_wait_finish(G_SUBPROCESS(source), result, NULL);
    g_clear_object(&reports);
    g_clear_object(&child);
    gboolean requested = stopping;
    stopping = FALSE;
    if (requested) render("Disconnected", "", "Connect");
    else render("Connection failed", failure, "Retry Connection");
    if (testing && requested && cycles == 1) gtk_button_clicked(GTK_BUTTON(button));
    else if (quitting || testing) g_application_quit(G_APPLICATION(app));
}

static void report(GObject *source, GAsyncResult *result, gpointer unused) {
    g_autofree char *line = g_data_input_stream_read_line_finish(reports, result, NULL, NULL);
    if (!line) {
        g_subprocess_wait_async(child, NULL, finished, NULL);
        return;
    }
    g_data_input_stream_read_line_async(reports, G_PRIORITY_DEFAULT, NULL, report, NULL);
    if (stopping) return;
    g_autoptr(JsonParser) parser = json_parser_new();
    if (!json_parser_load_from_data(parser, line, -1, NULL)) return;
    JsonObject *data = json_node_get_object(json_parser_get_root(parser));
    if (json_object_has_member(data, "error")) {
        g_free(failure);
        failure = g_strdup(json_object_get_string_member(data, "error"));
        return;
    }
    JsonArray *nts = json_object_get_array_member(data, "nts");
    g_autoptr(GString) text = g_string_new(NULL);
    gboolean connected = FALSE, legacy = FALSE;
    for (guint i = 0; i < json_array_get_length(nts); i++) {
        JsonObject *nt = json_array_get_object_element(nts, i);
        const char *status = json_object_get_string_member(nt, "status");
        if (g_str_equal(status, "connected")) connected = TRUE;
        if (g_str_equal(status, "unsupported")) { status = "MIDI only"; legacy = TRUE; }
        g_string_append_printf(text, "%s  ·  %s\n", json_object_get_string_member(nt, "name"), status);
    }
    g_string_append(text, json_object_get_string_member(data, "listen"));
    render(connected ? "Connected" : legacy ? "MIDI only" : "Waiting for NT", text->str, "Disconnect");
    if (!testing && !g_file_test(remember, G_FILE_TEST_EXISTS)) preference(remember, "on\n");
    if (testing && g_str_has_prefix(text->str, "127.0.0.1:")) {
        cycles++;
        gtk_menu_item_activate(GTK_MENU_ITEM(menu_toggle));
    }
}

static void stop(void) {
    if (stopping) return;
    stopping = TRUE;
    render("Disconnecting…", "", "Disconnect");
    g_output_stream_close(g_subprocess_get_stdin_pipe(child), NULL, NULL);
}

static void toggle(void) {
    if (child) {
        if (!testing) preference(remember, NULL);
        stop();
        return;
    }
    g_autofree char *dir = g_path_get_dirname(executable);
    g_autofree char *cli = g_build_filename(dir, "nt-bridge", NULL);
    const char *args[] = {cli, "serve", "--menu-bar", testing ? "--nt" : NULL,
        "no such NT", "--config", "/dev/null", "--listen", "127.0.0.1:0", NULL};
    g_autoptr(GError) error = NULL;
    child = g_subprocess_newv(args, G_SUBPROCESS_FLAGS_STDIN_PIPE | G_SUBPROCESS_FLAGS_STDOUT_PIPE, &error);
    if (!child) {
        render("Connection failed", error->message, "Retry Connection");
        if (testing) g_application_quit(G_APPLICATION(app));
        return;
    }
    g_free(failure);
    failure = g_strdup("The bridge stopped unexpectedly.");
    render("Starting…", "", "Cancel");
    reports = g_data_input_stream_new(g_subprocess_get_stdout_pipe(child));
    g_data_input_stream_read_line_async(reports, G_PRIORITY_DEFAULT, NULL, report, NULL);
}

static void quit(void) {
    quitting = TRUE;
    if (child) stop();
    else g_application_quit(G_APPLICATION(app));
}

static gboolean close_window(GtkWidget *sender, GdkEvent *event, gpointer unused) {
    if (has_tray) gtk_widget_hide(window);
    else quit();
    return TRUE;
}

static void tray_changed(AppIndicator *sender, gboolean connected, gpointer unused) {
    has_tray = connected;
    if (!connected) gtk_window_present(GTK_WINDOW(window));
}

static gboolean fallback(gpointer unused) {
    if (!has_tray) gtk_window_present(GTK_WINDOW(window));
    return G_SOURCE_REMOVE;
}

static void activate(GtkApplication *sender, gpointer unused) {
    if (window) { gtk_window_present(GTK_WINDOW(window)); return; }
    g_autofree char *dir = g_path_get_dirname(executable);
    g_autofree char *icons = g_build_filename(dir, "../share/icons/hicolor/256x256/apps", NULL);
    g_autofree char *image = g_build_filename(icons, "nt-bridge.png", NULL);
    window = gtk_application_window_new(app);
    gtk_window_set_title(GTK_WINDOW(window), "NT Bridge");
    gtk_window_set_icon_from_file(GTK_WINDOW(window), image, NULL);
    gtk_window_set_default_size(GTK_WINDOW(window), 320, -1);
    g_signal_connect(window, "delete-event", G_CALLBACK(close_window), NULL);

    GtkWidget *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 12);
    gtk_container_set_border_width(GTK_CONTAINER(box), 24);
    gtk_container_add(GTK_CONTAINER(window), box);
    summary = gtk_label_new(NULL);
    details = gtk_label_new(NULL);
    gtk_label_set_line_wrap(GTK_LABEL(details), TRUE);
    gtk_label_set_max_width_chars(GTK_LABEL(details), 44);
    gtk_label_set_selectable(GTK_LABEL(details), TRUE);
    button = gtk_button_new();
    gtk_style_context_add_class(gtk_widget_get_style_context(button), "suggested-action");
    login = gtk_check_button_new_with_label("Open at Login");
    g_autoptr(GdkPixbuf) logo = gdk_pixbuf_new_from_file_at_scale(image, 80, 80, TRUE, NULL);
    GtkWidget *widgets[] = {gtk_image_new_from_pixbuf(logo), summary, details, button, login};
    for (guint i = 0; i < G_N_ELEMENTS(widgets); i++)
        gtk_container_add(GTK_CONTAINER(box), widgets[i]);
    gtk_widget_show_all(box);
    g_signal_connect_swapped(button, "clicked", G_CALLBACK(toggle), NULL);

    GtkWidget *menu = gtk_menu_new();
    menu_status = gtk_menu_item_new();
    menu_details = gtk_menu_item_new();
    gtk_widget_set_sensitive(menu_status, FALSE);
    gtk_widget_set_sensitive(menu_details, FALSE);
    menu_toggle = gtk_menu_item_new();
    menu_login = gtk_check_menu_item_new_with_label("Open at Login");
    GtkWidget *exit_item = gtk_menu_item_new_with_label("Quit NT Bridge");
    GtkWidget *items[] = {menu_status, menu_details, gtk_separator_menu_item_new(),
        menu_toggle, menu_login, gtk_separator_menu_item_new(), exit_item};
    for (guint i = 0; i < G_N_ELEMENTS(items); i++)
        gtk_menu_shell_append(GTK_MENU_SHELL(menu), items[i]);
    gtk_widget_show_all(menu);
    sync_login();
    g_signal_connect(login, "toggled", G_CALLBACK(set_login), NULL);
    g_signal_connect(menu_login, "toggled", G_CALLBACK(set_login), NULL);
    g_signal_connect_swapped(menu_toggle, "activate", G_CALLBACK(toggle), NULL);
    g_signal_connect_swapped(exit_item, "activate", G_CALLBACK(quit), NULL);
    indicator = app_indicator_new_with_path("nt-bridge", "nt-bridge",
        APP_INDICATOR_CATEGORY_HARDWARE, icons);
    app_indicator_set_menu(indicator, GTK_MENU(menu));
    g_signal_connect(indicator, "connection-changed", G_CALLBACK(tray_changed), NULL);
    app_indicator_set_status(indicator, APP_INDICATOR_STATUS_ACTIVE);
    render("Disconnected", "", "Connect");
    if (testing) {
        fallback(NULL);
        g_assert_true(gtk_widget_get_visible(window));
        gtk_toggle_button_set_active(GTK_TOGGLE_BUTTON(login), TRUE);
        g_assert_true(g_file_test(autostart, G_FILE_TEST_EXISTS));
        gtk_check_menu_item_set_active(GTK_CHECK_MENU_ITEM(menu_login), FALSE);
        g_assert_false(g_file_test(autostart, G_FILE_TEST_EXISTS));
        gtk_button_clicked(GTK_BUTTON(button));
    } else {
        g_timeout_add(1000, fallback, NULL);
        if (g_file_test(remember, G_FILE_TEST_EXISTS)) toggle();
    }
}

int main(int argc, char **argv) {
    testing = argc == 2 && g_str_equal(argv[1], "--smoke-test");
    g_autofree char *scratch = NULL;
    if (testing) {
        scratch = g_dir_make_tmp("nt-bridge-XXXXXX", NULL);
        if (!scratch) return 1;
        g_setenv("XDG_CONFIG_HOME", scratch, TRUE);
    }
    executable = g_file_read_link("/proc/self/exe", NULL);
    remember = g_build_filename(g_get_user_config_dir(), "nt-bridge", "connected", NULL);
    autostart = g_build_filename(g_get_user_config_dir(), "autostart", "nt-bridge.desktop", NULL);
    app = gtk_application_new("com.nosuchdevice.NTBridge",
        testing ? G_APPLICATION_NON_UNIQUE : G_APPLICATION_DEFAULT_FLAGS);
    g_signal_connect(app, "activate", G_CALLBACK(activate), NULL);
    if (testing) { argc = 1; argv[1] = NULL; }
    int code = g_application_run(G_APPLICATION(app), argc, argv);
    g_object_unref(app);
    if (testing) {
        g_autofree char *dir = g_path_get_dirname(autostart);
        g_rmdir(dir);
        g_rmdir(scratch);
    }
    return testing && cycles != 2 ? 1 : code;
}
