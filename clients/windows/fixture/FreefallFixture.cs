using System;
using System.Drawing;
using System.Globalization;
using System.Windows.Forms;

// A local UI Automation target. No client, IPC, network, or input injection.
internal sealed class FixtureForm : Form
{
    private sealed class ApplyButton : Button
    {
        // PerformClick requires a visible parent. Exercise the same Click event
        // directly in the hidden self-test without creating a desktop window.
        internal void RaiseClickForTest() { OnClick(EventArgs.Empty); }
    }

    private readonly TextBox message = new TextBox();
    private readonly TextBox password = new TextBox();
    private readonly ApplyButton apply = new ApplyButton();
    private readonly Label status = new Label();
    private readonly bool offscreen;
    private int count;

    internal FixtureForm(bool offscreen)
    {
        this.offscreen = offscreen;
        Name = "FreefallFixture";
        Text = "Freefall Windows Fixture";
        Font = SystemFonts.MessageBoxFont;
        AutoScaleMode = AutoScaleMode.Dpi;
        AutoScaleDimensions = new SizeF(96, 96);
        FormBorderStyle = FormBorderStyle.FixedDialog;
        MaximizeBox = false;
        ClientSize = new Size(448, 224);
        if (offscreen)
        {
            ShowInTaskbar = false;
            StartPosition = FormStartPosition.Manual;
            Location = OutsideDesktop();
        }

        var note = new Label {
            Text = "Test controls only. Use sample text and leave Password blank.",
            Bounds = new Rectangle(18, 16, 412, 28)
        };
        var messageLabel = new Label {
            Text = "Message", Bounds = new Rectangle(18, 51, 88, 24)
        };
        message.Name = message.AccessibleName = "Message";
        message.SetBounds(110, 48, 320, 24);
        message.MaxLength = 64;
        message.TabIndex = 0;

        var passwordLabel = new Label {
            Text = "Password", Bounds = new Rectangle(18, 87, 88, 24)
        };
        password.Name = password.AccessibleName = "Password";
        password.UseSystemPasswordChar = true;
        password.SetBounds(110, 84, 320, 24);
        password.TabIndex = 1;

        apply.Name = apply.AccessibleName = apply.Text = "Apply";
        apply.SetBounds(110, 120, 94, 30);
        apply.TabIndex = 2;
        apply.Click += delegate {
            count++;
            status.Text = "Applied " + count.ToString(CultureInfo.InvariantCulture) + ": " + message.Text;
        };

        status.Name = "Status";
        status.Text = "Ready";
        status.SetBounds(18, 164, 412, 48);
        status.UseMnemonic = false;
        Controls.AddRange(new Control[] { note, messageLabel, message, passwordLabel, password, apply, status });
    }

    protected override bool ShowWithoutActivation { get { return true; } }

    protected override CreateParams CreateParams
    {
        get
        {
            var cp = base.CreateParams;
            if (offscreen) cp.ExStyle |= 0x08000000; // WS_EX_NOACTIVATE
            return cp;
        }
    }

    private Point OutsideDesktop()
    {
        Rectangle desktop = SystemInformation.VirtualScreen;
        return new Point(desktop.Left - Width - 100, desktop.Top);
    }

    protected override void OnShown(EventArgs e)
    {
        base.OnShown(e);
        // Some window managers reposition a form while it opens.
        if (offscreen)
        {
            Location = OutsideDesktop();
            // Don't leave an invisible window behind if the test runner exits.
            var timer = new Timer { Interval = 30000 };
            timer.Tick += delegate { timer.Dispose(); Close(); };
            timer.Start();
        }
    }

    private bool SelfTest()
    {
        if (Visible || status.Text != "Ready" || !password.UseSystemPasswordChar) return false;
        if (message.AccessibleName != "Message" || password.AccessibleName != "Password"
            || apply.AccessibleName != "Apply" || Controls["Status"] != status) return false;
        message.Text = "hello";
        apply.RaiseClickForTest();
        if (status.Text != "Applied 1: hello") return false;
        message.Text = "A & B";
        apply.RaiseClickForTest();
        return status.Text == "Applied 2: A & B" && !Visible;
    }

    [STAThread]
    private static int Main(string[] args)
    {
        bool test = args.Length == 1 && args[0] == "--self-test";
        bool background = args.Length == 1 && args[0] == "--offscreen";
        if (args.Length != 0 && !test && !background) return 2;
        Application.EnableVisualStyles();
        Application.SetCompatibleTextRenderingDefault(false);
        using (var form = new FixtureForm(background))
        {
            if (test) return form.SelfTest() ? 0 : 1;
            Application.Run(form);
        }
        return 0;
    }
}
