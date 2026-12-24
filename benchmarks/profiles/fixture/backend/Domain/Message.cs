using Newtonsoft.Json;

public static class Message
{
    public static string Render() => JsonConvert.SerializeObject(new { marker = "api-seed" });
}
