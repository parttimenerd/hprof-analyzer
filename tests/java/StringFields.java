// Fixture for tests/oql_string_fields.rs: dumps its own heap with the Strings
// the test queries. Usage: java StringFields.java <out.hprof>
import java.lang.management.ManagementFactory;
import com.sun.management.HotSpotDiagnosticMXBean;

public class StringFields {
    static class Ctx { String route = "/ctx/café"; }
    static class Holder {
        String latin = "/api/latin-marker";
        String wide = "日本-wide-marker";
        String none = null;
        Ctx ctx = new Ctx();
        Object other = new int[3];
    }
    static Holder holder = new Holder();

    public static void main(String[] a) throws Exception {
        ManagementFactory.getPlatformMXBean(HotSpotDiagnosticMXBean.class).dumpHeap(a[0], false);
    }
}
