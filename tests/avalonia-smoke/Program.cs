using Avalonia;
using Avalonia.Controls;
using Avalonia.Controls.ApplicationLifetimes;
using Avalonia.Input.Platform;
using Avalonia.Layout;
using Avalonia.Media;
using Avalonia.Themes.Fluent;
using Avalonia.Threading;

namespace AvaloniaSmoke;

public static class Program
{
    public static int ExitCode = 1;

    /// Pass --x11 to test Avalonia's default X11 backend through Xwayland
    /// instead of the native Wayland backend.
    public static bool UseX11Backend;

    /// Pass --showcase to open a translucent window (for blur and
    /// server-side decoration screenshots) instead of running the checks.
    public static bool Showcase;

    [STAThread]
    public static int Main(string[] args)
    {
        UseX11Backend = args.Contains("--x11");
        Showcase = args.Contains("--showcase");
        BuildAvaloniaApp().StartWithClassicDesktopLifetime(args);
        return ExitCode;
    }

    public static AppBuilder BuildAvaloniaApp()
    {
        var builder = AppBuilder.Configure<SmokeApp>();
        builder = UseX11Backend ? builder.UseX11() : builder.UseWayland();
        return builder
            .UseSkia()
            .UseHarfBuzz()
            .WithInterFont()
            .LogToTrace();
    }
}

public class SmokeApp : Application
{
    public override void Initialize() => Styles.Add(new FluentTheme());

    public override void OnFrameworkInitializationCompleted()
    {
        if (ApplicationLifetime is IClassicDesktopStyleApplicationLifetime desktop)
        {
            Window window = Program.Showcase ? new ShowcaseWindow() : new SmokeWindow();
            desktop.MainWindow = window;
            window.Show();
        }
        base.OnFrameworkInitializationCompleted();
    }
}

public class SmokeWindow : Window
{
    private readonly List<string> _failures = new();
    private readonly Button _menuButton;
    private readonly TextBox _textBox;

    public SmokeWindow()
    {
        Title = "Avalonia on Lindos";
        Width = 640;
        Height = 400;
        _textBox = new TextBox { PlaceholderText = "Type here", Width = 300 };
        _menuButton = new Button { Content = "Menu" };
        var menu = new MenuFlyout();
        menu.Items.Add(new MenuItem { Header = "First item" });
        menu.Items.Add(new MenuItem { Header = "Second item" });
        _menuButton.Flyout = menu;
        Content = new StackPanel
        {
            Margin = new Thickness(24),
            Spacing = 12,
            Children =
            {
                new TextBlock { Text = "Avalonia.Wayland on the Lindos compositor", FontSize = 20 },
                _textBox,
                _menuButton,
                new ComboBox { ItemsSource = new[] { "One", "Two", "Three" }, SelectedIndex = 0 },
            },
        };
        Opened += async (_, _) => await RunChecks();
    }

    private void Check(bool ok, string name, string detail)
    {
        Console.WriteLine($"  {(ok ? "PASS" : "FAIL")}  {name}  {detail}");
        if (!ok) _failures.Add(name);
    }

    private async Task RunChecks()
    {
        // Wait for the first activation configure (the window may open before
        // the compositor's first configure has been processed).
        for (var i = 0; i < 50 && !IsActive; i++)
            await Task.Delay(100);
        var platform = TryGetPlatformHandle()?.HandleDescriptor ?? "unknown";
        Console.WriteLine($"Avalonia {typeof(Window).Assembly.GetName().Version} ({(Program.UseX11Backend ? "X11 via Xwayland" : "native Wayland")}), platform handle: {platform}");

        // Wayland has no primary output; use the screen showing the window.
        var screen = Screens.ScreenFromWindow(this) ?? Screens.All.FirstOrDefault();
        Check(screen != null, "screens", screen == null ? "no screen" :
            $"{Screens.All.Count} screen(s); primary {screen.Bounds} @ {screen.Scaling:0.###}x, working area {screen.WorkingArea}");
        Check(RenderScaling > 0, "render scaling", $"{RenderScaling:0.###}");
        Check(IsActive, "window active", $"IsActive={IsActive}");
        Check(ClientSize.Width >= 600 && ClientSize.Height >= 360, "client size", $"{ClientSize}");

        // Popup (xdg_popup).
        _menuButton.Flyout!.ShowAt(_menuButton);
        await Task.Delay(500);
        Check(_menuButton.Flyout.IsOpen, "menu flyout", "popup opened");
        _menuButton.Flyout.Hide();

        // Maximize and restore.
        WindowState = WindowState.Maximized;
        await Task.Delay(700);
        var maximized = ClientSize;
        Check(WindowState == WindowState.Maximized && maximized.Width > 640, "maximize", $"{maximized}");
        WindowState = WindowState.Normal;
        await Task.Delay(700);
        Check(Math.Abs(ClientSize.Width - 640) < 2, "restore", $"{ClientSize}");

        // Modal dialog (transient xdg_toplevel with a parent).
        var dialog = new Window
        {
            Title = "Dialog",
            Width = 300,
            Height = 150,
            Content = new TextBlock { Text = "A modal dialog", Margin = new Thickness(20) },
        };
        var dialogTask = dialog.ShowDialog(this);
        await Task.Delay(700);
        Check(dialog.IsVisible && dialog.IsActive, "modal dialog", $"visible={dialog.IsVisible} active={dialog.IsActive}");
        dialog.Close();
        await dialogTask;

        // Clipboard round trip (wl_data_device).
        var clipboard = Clipboard;
        if (clipboard != null)
        {
            await clipboard.SetTextAsync("lindos-clipboard-check");
            await Task.Delay(200);
            var text = await clipboard.TryGetTextAsync();
            Check(text == "lindos-clipboard-check", "clipboard", $"read back {text ?? "<null>"}");
        }

        Console.WriteLine(_failures.Count == 0 ? "ALL CHECKS PASSED" : $"FAILED: {string.Join(", ", _failures)}");
        Program.ExitCode = _failures.Count == 0 ? 0 : 1;
        await Task.Delay(300);
        Close();
    }
}

/// A translucent window in the Lindos style: a frosted sidebar and a
/// lighter content area. Blur behind it comes from the compositor (the
/// `blur.app-ids` rule; Avalonia's Wayland backend has no blur API).
public class ShowcaseWindow : Window
{
    public ShowcaseWindow()
    {
        Title = "Avalonia on Lindos";
        Width = 720;
        Height = 440;
        TransparencyLevelHint = new[] { WindowTransparencyLevel.Blur, WindowTransparencyLevel.Transparent };
        Background = Brushes.Transparent;

        var sidebar = new Border
        {
            Width = 220,
            Background = new SolidColorBrush(Color.FromArgb(0x70, 0xF2, 0xF2, 0xF5)),
            Child = new StackPanel
            {
                Margin = new Thickness(16),
                Spacing = 10,
                Children =
                {
                    new TextBlock { Text = "Sidebar", FontWeight = FontWeight.SemiBold, FontSize = 15 },
                    new TextBlock { Text = "Wi-Fi" },
                    new TextBlock { Text = "Bluetooth" },
                    new TextBlock { Text = "Appearance" },
                },
            },
        };
        var content = new Border
        {
            Background = new SolidColorBrush(Color.FromArgb(0xC8, 0xFF, 0xFF, 0xFF)),
            Child = new StackPanel
            {
                Margin = new Thickness(24),
                Spacing = 12,
                Children =
                {
                    new TextBlock { Text = "Translucent Avalonia window", FontSize = 20, FontWeight = FontWeight.SemiBold },
                    new TextBlock { Text = "Server-side title bar and background blur by the Lindos compositor.", TextWrapping = TextWrapping.Wrap },
                    new Button { Content = "A button" },
                },
            },
        };
        var grid = new Grid { ColumnDefinitions = new ColumnDefinitions("Auto,*") };
        grid.Children.Add(sidebar);
        Grid.SetColumn(content, 1);
        grid.Children.Add(content);
        Content = grid;
        Opened += async (_, _) =>
        {
            Console.WriteLine($"Showcase open, transparency level {ActualTransparencyLevel}");
            await Task.Delay(TimeSpan.FromSeconds(20));
            Program.ExitCode = 0;
            Close();
        };
    }
}
