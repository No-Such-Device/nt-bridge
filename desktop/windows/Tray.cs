using System;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.Linq;
using System.Text;
using System.Threading;
using System.Web.Script.Serialization;
using System.Windows.Forms;
using Microsoft.Win32;

// Build against Windows' .NET Framework so the installer needs no runtime download.
sealed class Tray : ApplicationContext
{
    const string Name = "NT Bridge";
    const string Preferences = @"HKEY_CURRENT_USER\Software\NoSuchDevice\NT Bridge";
    const string Run = @"Software\Microsoft\Windows\CurrentVersion\Run";
    const string MutexName = @"Local\NoSuchDevice.NTBridge";
    readonly Control dispatcher = new Control();
    readonly NotifyIcon icon = new NotifyIcon();
    readonly ContextMenuStrip menu = new ContextMenuStrip();
    readonly ToolStripMenuItem header = new ToolStripMenuItem();
    readonly ToolStripMenuItem details = new ToolStripMenuItem();
    readonly ToolStripMenuItem toggle = new ToolStripMenuItem();
    readonly ToolStripMenuItem login = new ToolStripMenuItem("Open at Login");
    readonly bool testing;
    Process bridge;
    bool stopping, quitting;
    string failure;
    int testStep;

    [STAThread]
    static int Main(string[] args)
    {
        bool test = args.Contains("--smoke-test");
        bool first;
        using (var mutex = new Mutex(true, test ? null : MutexName, out first))
        using (var show = new EventWaitHandle(false, EventResetMode.AutoReset, test ? null : MutexName + ".Show"))
        {
            if (!first) { show.Set(); return 0; }
            Application.EnableVisualStyles();
            Application.SetCompatibleTextRenderingDefault(false);
            using (var tray = new Tray(test))
            {
                var watcher = ThreadPool.RegisterWaitForSingleObject(show,
                    (state, timeout) => tray.dispatcher.BeginInvoke((Action)tray.ShowMenu), null, -1, false);
                Application.Run(tray);
                watcher.Unregister(null);
                return !test || tray.testStep == 2 ? 0 : 1;
            }
        }
    }

    Tray(bool test)
    {
        testing = test;
        dispatcher.CreateControl();
        header.Enabled = details.Enabled = false;
        menu.Items.AddRange(new ToolStripItem[] {header, details, new ToolStripSeparator(),
            toggle, login, new ToolStripSeparator()});
        menu.Items.Add("Quit NT Bridge", null, (s, e) => Quit());
        toggle.Click += (s, e) => { if (bridge == null) Start(); else Stop(true); };
        login.Click += (s, e) => ToggleLogin();
        menu.Opening += (s, e) =>
            login.Checked = Registry.GetValue(@"HKEY_CURRENT_USER\" + Run, Name, null) != null;
        icon.Icon = Icon.ExtractAssociatedIcon(Application.ExecutablePath);
        icon.ContextMenuStrip = menu;
        icon.MouseClick += (s, e) => { if (e.Button == MouseButtons.Left) ShowMenu(); };
        icon.Visible = !test;
        Render("Disconnected", "", "Connect");
        if (test || (int)Registry.GetValue(Preferences, "Connect", 0) == 1)
            dispatcher.BeginInvoke((Action)Start);
    }

    void ShowMenu() { menu.Show(Cursor.Position); }

    void ToggleLogin()
    {
        try
        {
            using (var key = Registry.CurrentUser.CreateSubKey(Run))
            {
                if (login.Checked) key.DeleteValue(Name, false);
                else key.SetValue(Name, "\"" + Application.ExecutablePath + "\"");
            }
        }
        catch (Exception e) { MessageBox.Show(e.Message, Name); }
    }

    void Render(string status, string text, string action)
    {
        header.Text = icon.Text = Name + " — " + status;
        details.Text = text.Replace("&", "&&");
        details.Visible = text.Length != 0;
        toggle.Text = action;
        toggle.Enabled = !stopping;
    }

    void Remember(bool enabled)
    {
        if (!testing) Registry.SetValue(Preferences, "Connect", enabled ? 1 : 0);
    }

    void Start()
    {
        if (bridge != null || quitting) return;
        var info = new ProcessStartInfo(Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "nt-bridge.exe"),
            "serve --menu-bar" + (testing ? " --nt \"no such NT\" --listen 127.0.0.1:0 --config smoke.toml" : ""));
        info.UseShellExecute = false;
        info.CreateNoWindow = true;
        info.RedirectStandardInput = info.RedirectStandardOutput = true;
        info.StandardOutputEncoding = Encoding.UTF8;
        if (String.IsNullOrEmpty(info.EnvironmentVariables["HOME"]))
            info.EnvironmentVariables["HOME"] = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
        failure = "The bridge stopped unexpectedly.";
        try { bridge = Process.Start(info); }
        catch (Exception e) { Render("Connection failed", e.Message, "Retry Connection"); if (testing) Quit(); return; }
        Render("Starting…", "", "Cancel");
        // Drain the status pipe before posting exit, even on a fast startup error.
        var child = bridge;
        ThreadPool.QueueUserWorkItem(delegate {
            string line;
            while ((line = child.StandardOutput.ReadLine()) != null)
                dispatcher.BeginInvoke((Action<string>)Report, line);
            child.WaitForExit();
            dispatcher.BeginInvoke((Action)Finished);
        });
    }

    sealed class Module { public string name { get; set; } public string status { get; set; } }
    sealed class Snapshot
    {
        public string listen { get; set; }
        public Module[] nts { get; set; }
        public string error { get; set; }
    }

    void Report(string line)
    {
        if (stopping) return;
        var data = new JavaScriptSerializer().Deserialize<Snapshot>(line);
        if (data.error != null) { failure = data.error; return; }
        var state = data.nts.Any(x => x.status == "connected") ? "Connected" :
            data.nts.Any(x => x.status == "unsupported") ? "MIDI only" : "Waiting for NT";
        var labels = data.nts.Select(x => x.name + "  ·  " +
            (x.status == "unsupported" ? "MIDI only" : x.status));
        Render(state, String.Join("\n", labels.Concat(new[] {data.listen})), "Disconnect");
        Remember(true);
        if (testing && data.nts.Length == 0 && data.listen.StartsWith("127.0.0.1:"))
        {
            testStep++;
            toggle.PerformClick();
        }
    }

    void Stop(bool remember)
    {
        if (stopping) return;
        if (remember) Remember(false);
        stopping = true;
        Render("Disconnecting…", "", "Disconnect");
        bridge.StandardInput.Close();
    }

    void Finished()
    {
        bridge.Dispose();
        bridge = null;
        Render(stopping ? "Disconnected" : "Connection failed", stopping ? "" : failure,
            stopping ? "Connect" : "Retry Connection");
        bool retryTest = testing && stopping && testStep == 1;
        stopping = false;
        toggle.Enabled = true;
        if (retryTest) toggle.PerformClick();
        else if (quitting || testing) ExitThread();
    }

    void Quit()
    {
        quitting = true;
        if (bridge == null) ExitThread();
        else Stop(false);
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing) { icon.Dispose(); menu.Dispose(); dispatcher.Dispose(); }
        base.Dispose(disposing);
    }
}
