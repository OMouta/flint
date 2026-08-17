using Microsoft.UI.Xaml;

namespace Flint.App;

public sealed partial class MainWindow : Window
{
    public MainWindow()
    {
        InitializeComponent();
        Title = "Flint";
        Status.Text = "Native UI shell. Not connected to the core yet.";
    }
}
